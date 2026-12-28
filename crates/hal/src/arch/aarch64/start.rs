//! Bringing the machine up on ARM64: device tree, final page tables,
//! interrupt controller, and the other CPUs.

use alloc::boxed::Box;
use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::sync::atomic::Ordering;

use jk_core::fdt::{self, Fdt};

use super::{RAM, UART, gic, image_phys};
use crate::addr::{PHYS_OFFSET, PhysAddr};
use crate::boot::{self, BootInfo, Regions};
use crate::cpu::{self, MAX_CPUS};
use crate::paging::{self, Mmio, Prot};
use crate::sync::Once;
use crate::{thread, upcall};

// Addresses of the boot code's symbols. They are linked low, out of reach of
// the PC-relative addressing the high half uses, so take them as data.
global_asm!(
    ".section .rodata",
    ".balign 8",
    ".global jk_secondary_entry_addr",
    "jk_secondary_entry_addr: .quad jk_secondary_entry",
    ".global jk_secondary_ttbr1_addr",
    "jk_secondary_ttbr1_addr: .quad jk_secondary_ttbr1",
    ".global jk_kernel_start_addr",
    "jk_kernel_start_addr: .quad __kernel_start",
);

unsafe extern "C" {
    static jk_secondary_entry_addr: u64;
    static jk_secondary_ttbr1_addr: u64;
    static jk_kernel_start_addr: u64;
    static jk_vectors: u8;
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
// SAFETY: each stack is used by one CPU, and only after it overflowed its own.
unsafe impl Sync for EmergencyStack {}
static EMERGENCY: [EmergencyStack; MAX_CPUS] =
    [const { EmergencyStack(UnsafeCell::new([0; EMERGENCY_STACK])) }; MAX_CPUS];

static BOOT_INFO: Once<BootInfo> = Once::new();
static UART_MMIO: Once<Mmio> = Once::new();

/// Points this CPU at its per-CPU slot and at the exception vectors.
fn init_cpu_registers(id: usize) {
    let slot = cpu::slot(id);
    slot.emergency_sp
        .set(EMERGENCY[id].0.get() as usize + EMERGENCY_STACK);
    // SAFETY: the slot and the vector table are static; these registers
    // belong to the kernel.
    unsafe {
        asm!("msr tpidr_el1, {}", "msr vbar_el1, {}", "isb",
             in(reg) slot as *const _ as usize, in(reg) &raw const jk_vectors as usize, options(nostack));
    }
}

/// The device tree: at the address the VMM gave in x0, or at the start of
/// RAM, where the contract places it and QEMU leaves it for ELF kernels.
fn find_fdt(x0: u64) -> Fdt<'static> {
    for at in [x0, 0x4000_0000] {
        if at == 0 || at % 8 != 0 {
            continue;
        }
        // SAFETY: the boot tables map the first 512 GiB, so the header can
        // be read; nothing writes to the blob.
        let header = unsafe { core::slice::from_raw_parts(PhysAddr(at).as_ptr::<u8>(), 8) };
        let Ok(size) = fdt::total_size(header) else {
            continue;
        };
        if !(40..=2 << 20).contains(&size) {
            continue;
        }
        // SAFETY: as above, for the size the header declares, bounded to the
        // 2 MiB the contract allows; the blob is kept out of the allocator.
        let blob = unsafe { core::slice::from_raw_parts(PhysAddr(at).as_ptr::<u8>(), size) };
        if let Ok(fdt) = Fdt::new(blob) {
            DTB_AT.call_once(|| (at, size as u64));
            return fdt;
        }
    }
    panic!("no device tree at x0 ({x0:#x}) or at the start of RAM");
}

static DTB_AT: Once<(u64, u64)> = Once::new();

#[unsafe(no_mangle)]
extern "C" fn jk_hal_start(x0: u64) -> ! {
    init_cpu_registers(0);
    let fdt = find_fdt(x0);
    let root = fdt.root().expect("device tree has no root node");
    let cells = root.child_cells();

    let mut ram = Regions::new();
    for node in root
        .children()
        .filter(|n| n.prop_str("device_type") == Some("memory"))
    {
        for (start, len) in node.reg(cells) {
            ram.add(start, start.saturating_add(len));
        }
    }
    assert!(
        !ram.as_slice().is_empty(),
        "device tree describes no memory"
    );
    RAM.call_once(|| ram);

    let chosen = fdt.find("/chosen");
    let cmdline = chosen.and_then(|c| c.prop_str("bootargs")).unwrap_or("");
    let payload = chosen.and_then(|c| {
        let (start, end) = (
            c.prop_u64("linux,initrd-start")?,
            c.prop_u64("linux,initrd-end")?,
        );
        (start < end).then_some((PhysAddr(start), (end - start) as usize))
    });
    let payload = payload.or_else(|| boot::payload_from_cmdline(cmdline, &ram));
    let seed = chosen
        .and_then(|c| c.prop("rng-seed"))
        .map_or(boot::Seed::empty(), boot::Seed::from_bytes);

    // Everything that is RAM but already holds something.
    let mut free = ram;
    let &(dtb_at, dtb_size) = DTB_AT.get().expect("device tree located above");
    free.remove(dtb_at, dtb_at + dtb_size);
    // SAFETY: reading an address the linker wrote.
    let image_start = unsafe { jk_kernel_start_addr };
    free.remove(image_start, image_phys(&raw const __kernel_end as usize));
    for (start, len) in fdt.reservations() {
        free.remove(start, start.saturating_add(len));
    }
    if let Some((at, len)) = payload {
        free.remove(at.0, at.0 + len as u64);
    }
    boot::set_free(free);

    if let Some((uart, cells)) = fdt.find_compatible("arm,pl011")
        && let Some((addr, _)) = uart.reg(cells).next()
    {
        UART.store(PHYS_OFFSET + addr as usize, Ordering::Relaxed);
    }
    let uart_phys = (UART.load(Ordering::Relaxed) - PHYS_OFFSET) as u64;

    if let Some((psci, _)) = fdt
        .find_compatible("arm,psci-0.2")
        .or_else(|| fdt.find_compatible("arm,psci-1.0"))
        && psci.prop_str("method") == Some("smc")
    {
        super::PSCI_SMC.store(1, Ordering::Relaxed);
    }

    // CPUs: the boot CPU takes slot 0, the others follow in tree order.
    let boot_mpidr = gic::this_mpidr();
    cpu::slot(0).arch.mpidr.set(boot_mpidr);
    let mut cpus = 1;
    if let Some(node) = fdt.find("/cpus") {
        let cells = node.child_cells();
        for id in node
            .children()
            .filter(|n| n.prop_str("device_type") == Some("cpu"))
            .filter_map(|n| n.reg(cells).next())
        {
            if id.0 != boot_mpidr && cpus < MAX_CPUS {
                cpu::slot(cpus).arch.mpidr.set(id.0);
                cpus += 1;
            }
        }
    }

    build_page_tables(&ram, uart_phys);

    // A GICv3, or a GICv2 where the host cannot give a guest a GICv3.
    let kind = if let Some((node, cells)) = fdt.find_compatible("arm,gic-v3") {
        let mut regs = node.reg(cells);
        let (dist, _) = regs.next().expect("GICv3 without a distributor");
        let (redist, redist_len) = regs.next().expect("GICv3 without redistributors");
        gic::Kind::V3 {
            dist,
            redist,
            redist_len: redist_len as usize,
        }
    } else {
        let (node, cells) = fdt
            .find_compatible("arm,cortex-a15-gic")
            .or_else(|| fdt.find_compatible("arm,gic-400"))
            .expect("device tree has neither a GICv3 nor a GICv2");
        let mut regs = node.reg(cells);
        let (dist, _) = regs.next().expect("GICv2 without a distributor");
        let (cpu, _) = regs.next().expect("GICv2 without a CPU interface");
        gic::Kind::V2 { dist, cpu }
    };
    gic::init(kind);
    gic::init_cpu();
    super::init_time();
    super::set_timer(None);
    cpu::mark_online();

    // The PL031 real-time clock: its data register counts seconds since
    // the Unix epoch. Read once; time is kept by the counter from here on.
    let wall_clock = fdt
        .find_compatible("arm,pl031")
        .and_then(|(rtc, cells)| rtc.reg(cells).next())
        .map(|(addr, _)| {
            let rtc = Mmio::map(PhysAddr(addr), 0x1000);
            u64::from(rtc.read::<u32>(0))
        });

    // Message-signalled interrupts: a GICv2m frame turns a write by a
    // device into one of a range of shared interrupts.
    if let Some((addr, _)) = fdt
        .find_compatible("arm,gic-v2m-frame")
        .and_then(|(frame, cells)| frame.reg(cells).next())
    {
        gic::init_v2m(addr);
    }

    let pci = fdt
        .find_compatible("pci-host-ecam-generic")
        .and_then(|(host, cells)| {
            let (ecam, ecam_len) = host.reg(cells).next()?;
            // Each range is the address on the bus (three cells, the first
            // says what kind), the address the CPU sees and the size.
            let parent = cells.address as usize;
            let width = 12 + parent * 4 + 8;
            let range_of = |want: u64| {
                host.prop("ranges")?.chunks_exact(width).find_map(|range| {
                    let kind = fdt::read_cells(range, 0, 1)? >> 24 & 3;
                    let start = fdt::read_cells(range, 12, parent)?;
                    let len = fdt::read_cells(range, 12 + parent * 4, 2)?;
                    start.checked_add(len)?;
                    (kind == want).then_some((start, len))
                })
            };
            // 32-bit memory space: every register block fits there.
            let mmio = range_of(2).filter(|&(start, len)| start + len <= 1 << 32)?;
            Some(boot::PciHost {
                ecam: PhysAddr(ecam),
                buses: (ecam_len >> 20).clamp(1, 256) as u32,
                mmio,
                high: range_of(3).unwrap_or((0, 0)),
            })
        });

    upcall::jk_main(BOOT_INFO.call_once(|| BootInfo {
        ram,
        cmdline,
        payload,
        cpus,
        seed,
        wall_clock,
        pci,
    }))
}

/// Replaces the boot tables: RAM in the direct map without execute
/// permission, the kernel image with each section's own permissions, and
/// no identity mapping.
fn build_page_tables(ram: &Regions, uart_phys: u64) {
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
    // The read-only part of the image gets no writable alias.
    let mut direct = *ram;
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
    let uart = UART_MMIO.call_once(|| Mmio::map(PhysAddr(uart_phys), 0x1000));
    // SAFETY: the new tables map everything this code uses (image, stack in
    // the image's data, direct map) at the addresses it already has.
    unsafe {
        asm!("dsb ishst", "msr ttbr1_el1, {}", "isb", "tlbi vmalle1is", "dsb ish", "isb", in(reg) root, options(nostack))
    };
    UART.store(uart.base(), Ordering::Relaxed);
    super::activate_kernel_only();
}

/// What a secondary CPU needs before it can run Rust. The boot assembly
/// reads the first field.
#[repr(C)]
struct SecondaryBoot {
    stack_top: usize,
    id: usize,
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_secondary_start(record: &'static SecondaryBoot) -> ! {
    init_cpu_registers(record.id);
    super::activate_kernel_only();
    gic::init_cpu();
    super::set_timer(None);
    cpu::mark_online();
    upcall::jk_secondary_main()
}

pub(crate) fn start_secondaries() {
    let cpus = BOOT_INFO.get().map_or(1, |b| b.cpus);
    // SAFETY: reading addresses the linker wrote, and writing the boot
    // code's variable through the direct map before any secondary reads it.
    let entry = unsafe {
        let slot = PhysAddr(jk_secondary_ttbr1_addr).as_ptr::<u64>();
        slot.write_volatile(paging::kernel_root());
        // A secondary reads it before its MMU and caches are on, from
        // memory: the line must leave this CPU's cache, or a core that
        // keeps it there (a Cortex-A72) starts the CPU with a TTBR1 of 0.
        asm!("dc civac, {}", "dsb sy", in(reg) slot, options(nostack, preserves_flags));
        jk_secondary_entry_addr
    };
    for id in 1..cpus {
        let Some(stack_top) = thread::alloc_boot_stack() else {
            break;
        };
        let record = Box::leak(Box::new(SecondaryBoot { stack_top, id }));
        let before = cpu::online();
        let mpidr = cpu::slot(id).arch.mpidr.get();
        let status = super::psci(super::PSCI_CPU_ON, mpidr, entry, record as *const _ as u64);
        if status != 0 {
            crate::println!("jk: CPU {id} (mpidr {mpidr:#x}) did not start: PSCI error {status}");
            continue;
        }
        let deadline = super::now_ns() + 2_000_000_000;
        while cpu::online() == before && super::now_ns() < deadline {
            core::hint::spin_loop();
        }
        if cpu::online() == before {
            crate::println!("jk: CPU {id} (mpidr {mpidr:#x}) did not come up within 2 s");
        }
    }
}

//! The kernel a VMM is given.
//!
//! The build keeps full debug information so gdb and the backtrace names
//! work on what ships, and that makes the ELF about seventeen times larger
//! than what it loads (25 MB against 1.5 MB on ARM64). A VMM may read the
//! whole file into its own memory and keep it for the machine's life:
//! Spark does, and each machine cost 24 MB more on the host than the C
//! kernel's. The boot image is the same ELF without its debug sections,
//! and the build checks that it loads exactly what the full one loads.

use std::path::{Path, PathBuf};
use std::process::Command;

use jk_core::elf::{Elf, Machine};

use crate::{Arch, kernel_path, llvm_tool, run};

/// The image to give a VMM: `jkernel.boot` beside `jkernel`.
pub fn boot_path(arch: Arch, release: bool) -> PathBuf {
    kernel_path(arch, release).with_extension("boot")
}

fn machine(arch: Arch) -> Machine {
    match arch {
        Arch::Aarch64 => Machine::Aarch64,
        Arch::X86_64 => Machine::X86_64,
    }
}

/// Writes the boot image of `full` to `boot`, replacing it whole only
/// once it is checked.
pub fn make(arch: Arch, full: &Path, boot: &Path) -> Result<(), String> {
    let staged = boot.with_extension("boot.tmp");
    run(Command::new(llvm_tool("llvm-objcopy")?)
        .arg("--strip-debug")
        .arg(full)
        .arg(&staged))?;
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let checked = same_load(machine(arch), &read(full)?, &read(&staged)?);
    if let Err(e) = checked {
        let _ = std::fs::remove_file(&staged); // The error below is the one to report.
        return Err(format!("{}: {e}", staged.display()));
    }
    std::fs::rename(&staged, boot).map_err(|e| format!("{}: {e}", boot.display()))
}

/// What a VMM takes from an image: its entry point and, for each program
/// header, the header without its file offset and the bytes it covers.
type Load<'a> = (u64, Vec<([u32; 2], [u64; 4], &'a [u8])>);

fn load(machine: Machine, file: &[u8]) -> Result<Load<'_>, String> {
    let elf = Elf::parse(file, machine).map_err(|e| format!("{e:?}"))?;
    let start = usize::try_from(elf.phoff).map_err(|_| "program headers out of range")?;
    let table = file.get(start..).ok_or("program headers out of range")?;
    let mut out = Vec::new();
    for s in elf
        .segments(table, file.len() as u64)
        .map_err(|e| format!("{e:?}"))?
    {
        let bytes = usize::try_from(s.offset)
            .ok()
            .zip(usize::try_from(s.file_size).ok())
            .and_then(|(at, len)| file.get(at..at.checked_add(len)?))
            .ok_or("a segment's bytes are out of the file")?;
        out.push((
            [s.kind, s.flags],
            [s.vaddr, s.file_size, s.mem_size, s.align],
            bytes,
        ));
    }
    Ok((elf.entry, out))
}

/// Checks that `boot` loads the same segments, with the same bytes, at the
/// same addresses, and starts at the same entry as `full`.
fn same_load(machine: Machine, full: &[u8], boot: &[u8]) -> Result<(), String> {
    if load(machine, full)? == load(machine, boot)? {
        Ok(())
    } else {
        Err("the boot image does not load what the kernel loads".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ELF64 for ARM64 with one loadable segment of `code` at file
    /// offset 4096, then `tail` bytes standing for debug sections.
    fn image(code: &[u8], tail: usize) -> Vec<u8> {
        let mut f = vec![0u8; 4096];
        f[..4].copy_from_slice(b"\x7fELF");
        f[4] = 2;
        f[5] = 1;
        f[6] = 1;
        f[16..18].copy_from_slice(&2u16.to_le_bytes());
        f[18..20].copy_from_slice(&183u16.to_le_bytes());
        f[20..24].copy_from_slice(&1u32.to_le_bytes());
        f[24..32].copy_from_slice(&0x4008_0000u64.to_le_bytes());
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[54..56].copy_from_slice(&56u16.to_le_bytes());
        f[56..58].copy_from_slice(&1u16.to_le_bytes());
        let p = &mut f[64..120];
        p[0..4].copy_from_slice(&1u32.to_le_bytes());
        p[4..8].copy_from_slice(&5u32.to_le_bytes());
        p[8..16].copy_from_slice(&4096u64.to_le_bytes());
        p[16..24].copy_from_slice(&0x4008_0000u64.to_le_bytes());
        p[32..40].copy_from_slice(&(code.len() as u64).to_le_bytes());
        p[40..48].copy_from_slice(&(code.len() as u64 + 4096).to_le_bytes());
        p[48..56].copy_from_slice(&4096u64.to_le_bytes());
        f.extend_from_slice(code);
        f.resize(f.len() + tail, 0xdb);
        f
    }

    #[test]
    fn an_image_without_its_debug_sections_loads_the_same() {
        let code = [0x1fu8, 0x20, 0x03, 0xd5].repeat(64);
        assert_eq!(
            same_load(Machine::Aarch64, &image(&code, 1 << 20), &image(&code, 0)),
            Ok(())
        );
    }

    #[test]
    fn a_changed_byte_of_code_is_refused() {
        let code = [0x1fu8, 0x20, 0x03, 0xd5].repeat(64);
        let mut other = code.clone();
        other[100] ^= 1;
        assert!(same_load(Machine::Aarch64, &image(&code, 0), &image(&other, 0)).is_err());
    }

    #[test]
    fn a_changed_entry_or_size_is_refused() {
        let code = [0u8; 256];
        let full = image(&code, 0);
        let mut moved = full.clone();
        moved[24] = 0x40;
        assert!(same_load(Machine::Aarch64, &full, &moved).is_err());
        let mut bigger = full.clone();
        bigger[64 + 40] ^= 0x10;
        assert!(same_load(Machine::Aarch64, &full, &bigger).is_err());
    }

    #[test]
    fn a_truncated_boot_image_is_refused() {
        let full = image(&[7u8; 256], 0);
        assert!(same_load(Machine::Aarch64, &full, &full[..4200]).is_err());
        assert!(same_load(Machine::Aarch64, &full, &full[..40]).is_err());
    }
}

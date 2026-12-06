//! The system calls a program's code makes, as far as its instructions
//! say: what `burrow` reads to tell, before an image boots, which calls
//! the program makes that this kernel does not have.
//!
//! A call whose number the code sets with an immediate right before the
//! trap is read: `mov x8, #n` … `svc #0` on ARM64, `mov eax, n` …
//! `syscall` on x86_64, with nothing between them that could change the
//! number or jump. Go makes most of its calls through functions that take
//! the number as their first argument (`syscall.Syscall6` and the like);
//! a call to one of them is read the same way, with the number in x0 or
//! in eax. They are found by the program's symbol table or, in a Go
//! program without one, by Go's own table of functions (`.gopclntab`). A call whose number
//! comes from a register or from memory (a C library's generic
//! `syscall()`) is only counted. So the list is of calls the program
//! certainly makes, not of every call it may make.
//!
//! The file is someone else's: every offset is checked, and the work is
//! bounded by the size of the executable segments.

use alloc::collections::BTreeSet;

use super::syscalls::Arch;
use crate::elf::{Elf, ElfError, Machine, PF_X, PT_LOAD};

/// What the instructions of a program say about its system calls.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Uses {
    /// The numbers set with an immediate before a trap.
    pub numbers: BTreeSet<u16>,
    /// Traps whose number the code does not set with an immediate.
    pub unknown: usize,
}

/// How far back from a trap the number is looked for, in instructions on
/// ARM64 and in bytes on x86_64: compilers put it a few instructions
/// before, among the arguments.
const LOOK_BACK_ARM: usize = 16;
const LOOK_BACK_X86: usize = 32;
/// The numbers that are system calls on either architecture; a larger
/// immediate before a trap is something else.
const MAX_NUMBER: u32 = 1024;

/// Functions whose first argument is the number of the call they make:
/// Go's, across the versions that moved them.
const WRAPPERS: &[&[u8]] = &[
    b"syscall.Syscall",
    b"syscall.Syscall6",
    b"syscall.RawSyscall",
    b"syscall.RawSyscall6",
    b"syscall.rawSyscallNoError",
    b"syscall.RawSyscallNoError",
    b"internal/runtime/syscall.Syscall6",
    b"internal/runtime/syscall/linux.Syscall6",
    b"runtime/internal/syscall.Syscall6",
];

const SHT_SYMTAB: u32 = 2;
const SHDR_SIZE: usize = 64;
const SYM_SIZE: usize = 24;
/// More sections than any real program has; past it the table is not read.
const MAX_SECTIONS: usize = 1 << 16;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// `file[offset..offset + len]`, if it is in the file.
fn range(file: &[u8], offset: u64, len: u64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(usize::try_from(len).ok()?)?;
    file.get(start..end)
}

/// The addresses of the [`WRAPPERS`] in the program's symbol table; none
/// when it has no table (a stripped program) or the table is not sound.
fn wrappers(file: &[u8]) -> BTreeSet<u64> {
    let mut found = BTreeSet::new();
    let header = || -> Option<(u64, usize)> {
        let shoff = u64_at(file, 40)?;
        let entsize = u16_at(file, 58)? as usize;
        let count = u16_at(file, 60)? as usize;
        (entsize == SHDR_SIZE && count <= MAX_SECTIONS).then_some((shoff, count))
    };
    let Some((shoff, count)) = header() else {
        return found;
    };
    let Some(sections) = range(file, shoff, (count * SHDR_SIZE) as u64) else {
        return found;
    };
    let section = |i: usize| -> Option<(u32, u32, u64, u64)> {
        let s = sections.get(i * SHDR_SIZE..(i + 1) * SHDR_SIZE)?;
        // Type, link, offset, size.
        Some((
            u32_at(s, 4)?,
            u32_at(s, 40)?,
            u64_at(s, 24)?,
            u64_at(s, 32)?,
        ))
    };
    let section_names = u16_at(file, 62)
        .and_then(|i| section(i as usize))
        .and_then(|(_, _, o, s)| range(file, o, s));
    let name_of = |i: usize| {
        sections
            .get(i * SHDR_SIZE..)
            .and_then(|s| u32_at(s, 0))
            .zip(section_names)
            .and_then(|(at, names)| names.get(at as usize..))
            .and_then(|tail| tail.split(|b| *b == 0).next())
    };
    // Where `.text` is loaded: Go counts its functions from there.
    let text = (0..count)
        .find(|&i| name_of(i) == Some(b".text".as_slice()))
        .and_then(|i| u64_at(sections, i * SHDR_SIZE + 16));
    for i in 0..count {
        let Some((kind, link, offset, size)) = section(i) else {
            continue;
        };
        if name_of(i) == Some(b".gopclntab".as_slice()) {
            if let Some(table) = range(file, offset, size) {
                go_functions(table, text, &mut found);
            }
            continue;
        }
        if kind != SHT_SYMTAB {
            continue;
        }
        let Some(symbols) = range(file, offset, size) else {
            continue;
        };
        let Some(names) = section(link as usize).and_then(|(_, _, o, s)| range(file, o, s)) else {
            continue;
        };
        for sym in symbols.as_chunks::<SYM_SIZE>().0 {
            let (Some(name), Some(value)) = (u32_at(sym, 0), u64_at(sym, 8)) else {
                continue;
            };
            let Some(tail) = names.get(name as usize..) else {
                continue;
            };
            let name = tail.split(|b| *b == 0).next().unwrap_or_default();
            if value != 0 && WRAPPERS.contains(&name) {
                found.insert(value);
            }
        }
    }
    found
}

/// Reads `file`, an ELF executable or library, and returns its
/// architecture and the system calls its code makes.
pub fn scan(file: &[u8]) -> Result<(Arch, Uses), ElfError> {
    let (elf, machine) = match Elf::parse(file, Machine::Aarch64) {
        Ok(elf) => (elf, Machine::Aarch64),
        Err(ElfError::WrongMachine) => (Elf::parse(file, Machine::X86_64)?, Machine::X86_64),
        Err(e) => return Err(e),
    };
    let table = usize::try_from(elf.phoff)
        .ok()
        .and_then(|at| file.get(at..))
        .ok_or(ElfError::Truncated)?;
    let mut uses = Uses::default();
    let wrappers = wrappers(file);
    for s in elf.segments(table, file.len() as u64)? {
        if s.kind != PT_LOAD || s.flags & PF_X == 0 {
            continue;
        }
        // `segments` checked the range against the file.
        let start = s.offset as usize;
        let code = &file[start..start + s.file_size as usize];
        match machine {
            Machine::Aarch64 => scan_aarch64(code, s.vaddr, &wrappers, &mut uses),
            Machine::X86_64 => scan_x86_64(code, s.vaddr, &wrappers, &mut uses),
        }
    }
    let arch = match machine {
        Machine::Aarch64 => Arch::Aarch64,
        Machine::X86_64 => Arch::X86_64,
    };
    Ok((arch, uses))
}

/// Adds to `found` the entry of every [`WRAPPERS`] function in `table`,
/// Go's table of functions as Go 1.18 and later write it. `text` is where
/// `.text` is loaded, for a table that leaves its own start of the code
/// for the linker to fill in.
fn go_functions(table: &[u8], text_section: Option<u64>, found: &mut BTreeSet<u64>) {
    let mut read = || -> Option<()> {
        let magic = u32_at(table, 0)?;
        // 1.18 and 1.20 (and later); 8-byte pointers.
        if !matches!(magic, 0xffff_fff0 | 0xffff_fff1) || *table.get(7)? != 8 {
            return None;
        }
        let nfunc = usize::try_from(u64_at(table, 8)?).ok()?;
        let text = match u64_at(table, 24)? {
            0 => text_section?,
            text => text,
        };
        let names = usize::try_from(u64_at(table, 32)?).ok()?;
        let funcs = usize::try_from(u64_at(table, 64)?).ok()?;
        // Each function takes 8 bytes of the table at least.
        if nfunc > table.len() / 8 {
            return None;
        }
        for i in 0..nfunc {
            let entry = u32_at(table, funcs.checked_add(i * 8)?)?;
            let func = funcs.checked_add(u32_at(table, funcs.checked_add(i * 8 + 4)?)? as usize)?;
            let name = names.checked_add(u32_at(table, func.checked_add(4)?)? as usize)?;
            let Some(tail) = table.get(name..) else {
                continue;
            };
            let name = tail.split(|b| *b == 0).next().unwrap_or_default();
            if WRAPPERS.contains(&name) {
                found.insert(text.wrapping_add(u64::from(entry)));
            }
        }
        Some(())
    };
    let _ = read();
}

const SVC_0: u32 = 0xd400_0001;

/// Records `number`: the call's, or an unknown one.
fn record(uses: &mut Uses, number: Option<u16>) {
    match number {
        Some(n) => {
            uses.numbers.insert(n);
        }
        None => uses.unknown += 1,
    }
}

fn scan_aarch64(code: &[u8], base: u64, wrappers: &BTreeSet<u64>, uses: &mut Uses) {
    let words: alloc::vec::Vec<u32> = code
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect();
    for (at, &word) in words.iter().enumerate() {
        let before = &words[at.saturating_sub(LOOK_BACK_ARM)..at];
        if word == SVC_0 {
            record(uses, number_aarch64(before, 8));
        } else if word & 0xfc00_0000 == 0x9400_0000 && !wrappers.is_empty() {
            // BL: a call to a wrapper has the number in x0.
            let offset = (((word & 0x03ff_ffff) << 6) as i32 >> 6) as i64 * 4;
            let pc = base.wrapping_add(at as u64 * 4);
            if wrappers.contains(&pc.wrapping_add(offset as u64)) {
                record(uses, number_aarch64(before, 0));
            }
        }
    }
}

/// The number in register `reg` at the end of `before`, when an
/// instruction in it sets it with an immediate and nothing after that
/// changes it or jumps.
fn number_aarch64(before: &[u32], reg: u32) -> Option<u16> {
    for &ins in before.iter().rev() {
        // MOVZ xN/wN, #imm16 (shift 0): `mov xN, #n`.
        if ins & 0x7fe0_0000 == 0x5280_0000 && ins & 0x1f == reg {
            let n = (ins >> 5) & 0xffff;
            return (n < MAX_NUMBER).then_some(n as u16);
        }
        // ORR xN/wN, xzr, #bitmask: also `mov xN, #n`, which Go writes so
        // whenever n is a bitmask (63, 56, …).
        if ins & 0x7f80_03e0 == 0x3200_03e0 && ins & 0x1f == reg {
            let n = bitmask(ins)?;
            return (n < u64::from(MAX_NUMBER)).then_some(n as u16);
        }
        if branches_aarch64(ins) || writes(ins, reg) {
            return None;
        }
    }
    None
}

/// The immediate of a logical instruction (`DecodeBitMasks` of the Arm
/// architecture): a run of ones, rotated, repeated across the register.
fn bitmask(ins: u32) -> Option<u64> {
    let wide = ins >> 31 == 1;
    let n = (ins >> 22) & 1;
    let immr = (ins >> 16) & 0x3f;
    let imms = (ins >> 10) & 0x3f;
    if !wide && n == 1 {
        return None;
    }
    let combined = (n << 6) | (!imms & 0x3f);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    if len < 1 {
        return None;
    }
    let size = 1u32 << len;
    let levels = size - 1;
    let (s, r) = (imms & levels, immr & levels);
    if s == levels {
        return None;
    }
    let ones = (1u64 << (s + 1)) - 1;
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    let element = ((ones >> r) | (ones << ((size - r) % size))) & mask;
    let mut value = 0u64;
    let width = if wide { 64 } else { 32 };
    let mut at = 0;
    while at < width {
        value |= element << at;
        at += size;
    }
    Some(value)
}

fn branches_aarch64(ins: u32) -> bool {
    ins & 0x7c00_0000 == 0x1400_0000 // B, BL
        || ins & 0xfe00_0000 == 0xd600_0000 // BR, BLR, RET
        || ins & 0x7e00_0000 == 0x3400_0000 // CBZ, CBNZ
        || ins & 0x7e00_0000 == 0x3600_0000 // TBZ, TBNZ
        || ins & 0xff00_0010 == 0x5400_0000 // B.cond
        || ins == SVC_0
}

/// Whether `ins` may write register `reg`: anything whose destination
/// field is `reg`, or a load pair whose second register is. A store of it
/// is counted too; that only turns a known number into an unknown one.
fn writes(ins: u32, reg: u32) -> bool {
    let pair = ins & 0x3a00_0000 == 0x2800_0000;
    ins & 0x1f == reg || (pair && (ins >> 10) & 0x1f == reg)
}

fn scan_x86_64(code: &[u8], base: u64, wrappers: &BTreeSet<u64>, uses: &mut Uses) {
    for at in 0..code.len() {
        let before = &code[at.saturating_sub(LOOK_BACK_X86)..at];
        if code[at..].starts_with(&[0x0f, 0x05]) {
            record(uses, number_x86_64(before));
        } else if code[at] == 0xe8 && !wrappers.is_empty() {
            // CALL rel32: a call to a wrapper has the number in eax, as
            // Go's register ABI passes the first argument.
            let Some(rel) = code.get(at + 1..at + 5) else {
                continue;
            };
            let rel = i32::from_le_bytes([rel[0], rel[1], rel[2], rel[3]]) as i64;
            let next = base.wrapping_add(at as u64 + 5);
            if wrappers.contains(&next.wrapping_add(rel as u64)) {
                record(uses, number_x86_64(before));
            }
        }
    }
}

/// The number in eax at the end of `before`. x86 code cannot be read
/// backwards, so this looks for the encodings compilers use to set eax
/// and takes the nearest: `mov eax, imm32` (b8), `mov rax, imm32`
/// (48 c7 c0) and `xor eax, eax` (31 c0 or 33 c0) right before the trap.
/// A b8 byte can also be part of another instruction; one that is the
/// last byte of a ModRM-taking opcode, or whose immediate is no call
/// number, is not taken.
fn number_x86_64(before: &[u8]) -> Option<u16> {
    // What came before an earlier trap set that trap's number: eax then
    // holds its result.
    let before = match before.windows(2).rposition(|w| w == [0x0f, 0x05]) {
        Some(at) => &before[at + 2..],
        None => before,
    };
    let n = before.len();
    if n >= 2 && matches!(before[n - 2..], [0x31, 0xc0] | [0x33, 0xc0]) {
        return Some(0);
    }
    if n >= 7 && before[n - 7..n - 4] == [0x48, 0xc7, 0xc0] {
        return immediate(&before[n - 4..]);
    }
    // The nearest `mov eax, imm32` that ends at or before the trap.
    (0..n.saturating_sub(4)).rev().find_map(|i| {
        if before[i] != 0xb8 {
            return None;
        }
        // After 8b, 89, 8d, 0f … the byte is a ModRM, not an opcode; a
        // REX.W prefix makes it `mov r64, imm64`; 41 targets r8d.
        if i > 0
            && matches!(
                before[i - 1],
                0x0f | 0x41 | 0x48 | 0x49 | 0x89 | 0x8b | 0x8d | 0xc7
            )
        {
            return None;
        }
        immediate(&before[i + 1..i + 5])
    })
}

fn immediate(b: &[u8]) -> Option<u16> {
    let n = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    (n < MAX_NUMBER).then_some(n as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::tests::sample;
    use std::vec;
    use std::vec::Vec;

    /// `sample`'s image with `code` as its one executable segment.
    fn image(machine: u16, code: &[u8]) -> Vec<u8> {
        let mut f = sample(machine, 2);
        assert!(code.len() <= 0x100);
        f[0x100..0x100 + code.len()].copy_from_slice(code);
        f[64 + 32..64 + 40].copy_from_slice(&(code.len() as u64).to_le_bytes());
        f
    }

    fn arm(words: &[u32]) -> Vec<u8> {
        image(
            183,
            &words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )
    }

    const NOP: u32 = 0xd503_201f;
    fn movz(reg: u32, n: u32) -> u32 {
        0xd280_0000 | (n << 5) | reg
    }

    #[test]
    fn reads_the_number_set_before_svc_on_arm64() {
        // write(1, …): mov x8, #64; mov x0, #1; svc #0. And exit_group
        // with w8, and the number set a few instructions earlier.
        let f = arm(&[
            movz(8, 64),
            movz(0, 1),
            SVC_0,
            0x5280_0000 | (94 << 5) | 8,
            SVC_0,
            movz(8, 400),
            NOP,
            NOP,
            movz(1, 2),
            SVC_0,
        ]);
        let (arch, uses) = scan(&f).unwrap();
        assert_eq!(arch, Arch::Aarch64);
        assert_eq!(uses.numbers.into_iter().collect::<Vec<_>>(), [64, 94, 400]);
        assert_eq!(uses.unknown, 0);
    }

    #[test]
    fn reads_a_number_go_sets_with_orr() {
        // orr x0, xzr, #63 (Go's `MOVD $63, R0`); orr w8, wzr, #56;
        // orr x8, xzr, #0x5555555555555555 is no call number.
        assert_eq!(bitmask(0xb240_17e0), Some(63));
        assert_eq!(bitmask(0x321d_0be8), Some(56));
        let f = arm(&[0xb240_17e8, SVC_0, 0x321d_0be8, SVC_0, 0xb200_f3e8, SVC_0]);
        let (_, uses) = scan(&f).unwrap();
        assert_eq!(uses.numbers.into_iter().collect::<Vec<_>>(), [56, 63]);
        assert_eq!(uses.unknown, 1);
    }

    #[test]
    fn a_number_from_a_register_or_across_a_branch_is_unknown_on_arm64() {
        let f = arm(&[
            // mov x8, x1; svc #0
            0xaa01_03e8,
            SVC_0,
            // mov x8, #63; b .+8; svc #0
            movz(8, 63),
            0x1400_0002,
            SVC_0,
            // ldr x8, [sp]; svc #0
            0xf940_03e8,
            SVC_0,
            // a trap with no number before it at all
            SVC_0,
        ]);
        let (_, uses) = scan(&f).unwrap();
        assert!(uses.numbers.is_empty());
        assert_eq!(uses.unknown, 4);
    }

    #[test]
    fn reads_the_number_set_before_syscall_on_x86_64() {
        let code = [
            // mov eax, 1; mov edi, 1; syscall
            0xb8, 1, 0, 0, 0, 0xbf, 1, 0, 0, 0, 0x0f, 0x05, // mov rax, 231; syscall
            0x48, 0xc7, 0xc0, 231, 0, 0, 0, 0x0f, 0x05, // xor eax, eax; syscall
            0x31, 0xc0, 0x0f, 0x05,
        ];
        let (arch, uses) = scan(&image(62, &code)).unwrap();
        assert_eq!(arch, Arch::X86_64);
        assert_eq!(uses.numbers.into_iter().collect::<Vec<_>>(), [0, 1, 231]);
        assert_eq!(uses.unknown, 0);
    }

    #[test]
    fn a_b8_inside_another_instruction_is_not_a_number_on_x86_64() {
        let code = [
            // mov rdi, [rax + 0x2a]: 48 8b b8 2a 00 00 00; syscall
            0x48, 0x8b, 0xb8, 0x2a, 0, 0, 0, 0x0f, 0x05,
            // mov eax, 0x12345678 (no call number); syscall
            0xb8, 0x78, 0x56, 0x34, 0x12, 0x0f, 0x05,
        ];
        let (_, uses) = scan(&image(62, &code)).unwrap();
        assert!(uses.numbers.is_empty());
        assert_eq!(uses.unknown, 2);
    }

    /// Gives `f` a symbol table with `name` at `value`.
    fn with_symbol(f: &mut Vec<u8>, name: &[u8], value: u64) {
        let strtab = f.len() as u64;
        f.push(0);
        f.extend_from_slice(name);
        f.push(0);
        let strsize = f.len() as u64 - strtab;
        let symtab = f.len() as u64;
        f.extend_from_slice(&[0; SYM_SIZE]);
        let mut sym = [0u8; SYM_SIZE];
        sym[0..4].copy_from_slice(&1u32.to_le_bytes());
        sym[8..16].copy_from_slice(&value.to_le_bytes());
        f.extend_from_slice(&sym);
        let shoff = f.len() as u64;
        f.extend_from_slice(&[0; SHDR_SIZE]);
        for (kind, link, offset, size) in [
            (SHT_SYMTAB, 2u32, symtab, 2 * SYM_SIZE as u64),
            (3, 0, strtab, strsize),
        ] {
            let mut s = [0u8; SHDR_SIZE];
            s[4..8].copy_from_slice(&kind.to_le_bytes());
            s[24..32].copy_from_slice(&offset.to_le_bytes());
            s[32..40].copy_from_slice(&size.to_le_bytes());
            s[40..44].copy_from_slice(&link.to_le_bytes());
            f.extend_from_slice(&s);
        }
        f[40..48].copy_from_slice(&shoff.to_le_bytes());
        f[58..60].copy_from_slice(&(SHDR_SIZE as u16).to_le_bytes());
        f[60..62].copy_from_slice(&3u16.to_le_bytes());
    }

    /// Where `sample` loads its code.
    const BASE: u64 = 0x40_1100;

    #[test]
    fn reads_the_number_given_to_a_go_wrapper_on_arm64() {
        let mut f = arm(&[
            movz(0, 285),
            // BL to the fifth word.
            0x9400_0003,
            // BL somewhere that is no wrapper: not read.
            0x9400_0040,
            NOP,
            // The wrapper: mov x8, x0; svc #0.
            0xaa00_03e8,
            SVC_0,
        ]);
        let (_, without) = scan(&f).unwrap();
        assert!(
            without.numbers.is_empty(),
            "a stripped program: only the trap"
        );
        with_symbol(&mut f, b"syscall.Syscall6", BASE + 16);
        let (_, uses) = scan(&f).unwrap();
        assert_eq!(uses.numbers.into_iter().collect::<Vec<_>>(), [285]);
        assert_eq!(uses.unknown, 1, "the wrapper's own trap");
    }

    #[test]
    fn reads_the_number_given_to_a_go_wrapper_on_x86_64() {
        // mov eax, 76; call +40; 40 bytes of nop; the wrapper: syscall.
        let mut code = vec![0xb8, 76, 0, 0, 0, 0xe8, 40, 0, 0, 0];
        code.extend_from_slice(&[0x90; 40]);
        code.extend_from_slice(&[0x0f, 0x05]);
        let mut f = image(62, &code);
        with_symbol(&mut f, b"internal/runtime/syscall.Syscall6", BASE + 50);
        let (_, uses) = scan(&f).unwrap();
        assert_eq!(uses.numbers.into_iter().collect::<Vec<_>>(), [76]);
        assert_eq!(uses.unknown, 1);
    }

    #[test]
    fn a_symbol_table_out_of_the_file_is_ignored() {
        let mut f = arm(&[movz(0, 285), 0x9400_0001, SVC_0]);
        with_symbol(&mut f, b"syscall.Syscall6", BASE + 8);
        let len = f.len();
        // The symbol table's size past the end of the file.
        let shoff = u64_at(&f, 40).unwrap() as usize;
        f[shoff + SHDR_SIZE + 32..shoff + SHDR_SIZE + 40]
            .copy_from_slice(&(len as u64).to_le_bytes());
        let (_, uses) = scan(&f).unwrap();
        assert!(uses.numbers.is_empty());
        assert_eq!(uses.unknown, 1);
    }

    #[test]
    fn code_outside_executable_segments_is_not_read() {
        let mut f = arm(&[movz(8, 64), SVC_0]);
        // The segment is readable only.
        f[64 + 4..64 + 8].copy_from_slice(&crate::elf::PF_R.to_le_bytes());
        assert_eq!(scan(&f).unwrap().1, Uses::default());
    }

    #[test]
    fn what_is_not_an_elf_file_is_refused() {
        assert_eq!(scan(b"#!/bin/sh\n").err(), Some(ElfError::Truncated));
        let mut f = arm(&[SVC_0]);
        f[0] = b'X';
        assert_eq!(scan(&f).err(), Some(ElfError::BadMagic));
        let mut f = arm(&[SVC_0]);
        f[18] = 3;
        assert_eq!(scan(&f).err(), Some(ElfError::WrongMachine));
    }
}

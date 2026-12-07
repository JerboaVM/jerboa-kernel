//! Builds the vDSO: the small shared object the kernel maps into every
//! program so that reading the clock does not need a system call.
//!
//! C libraries and the Go runtime find it through `AT_SYSINFO_EHDR` and
//! look its functions up the way a dynamic linker would: program headers,
//! the dynamic section, the SysV hash table, the symbol table and the
//! version definitions. This module writes exactly those, around machine
//! code the hardware layer provides. Nothing else links the kernel's
//! build to a tool chain for Linux shared objects.
//!
//! The image is one page. The code starts at `TEXT_OFFSET`, a fixed place
//! so that it can find the data page the kernel maps right before the
//! image by its distance alone.

use alloc::vec::Vec;

/// Size of the image: one page.
pub const IMAGE_SIZE: usize = 4096;
/// Where the code starts in the image.
pub const TEXT_OFFSET: usize = 0x800;
/// The name the object goes by, as on Linux.
pub const SONAME: &str = "linux-vdso.so.1";

/// `e_machine` of x86_64.
pub const EM_X86_64: u16 = 62;
/// `e_machine` of ARM64.
pub const EM_AARCH64: u16 = 183;

/// A function the vDSO exports.
#[derive(Clone, Copy, Debug)]
pub struct Symbol<'a> {
    pub name: &'a str,
    /// Offset of the function in the code.
    pub offset: usize,
    pub size: usize,
}

/// Why an image could not be built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VdsoError {
    /// The tables do not fit before the code, or the code and the section
    /// headers do not fit in the page.
    TooLarge,
    /// A symbol lies outside the code.
    BadSymbol,
}

/// The hash of the SysV ELF hash table, also used for version names.
pub fn elf_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in name {
        h = (h << 4).wrapping_add(u32::from(b));
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SHT_HASH: u32 = 5;
const SHT_DYNAMIC: u32 = 6;
const SHT_DYNSYM: u32 = 11;
const SHT_GNU_VERDEF: u32 = 0x6fff_fffd;
const SHT_GNU_VERSYM: u32 = 0x6fff_ffff;
const SHF_ALLOC: u64 = 2;
const SHF_EXECINSTR: u64 = 4;
const DT_NULL: u64 = 0;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;
const DT_SONAME: u64 = 14;
const DT_VERSYM: u64 = 0x6fff_fff0;
const DT_VERDEF: u64 = 0x6fff_fffc;
const DT_VERDEFNUM: u64 = 0x6fff_fffd;

/// Index of the code's section, which every symbol names.
const TEXT_SECTION: u16 = 7;
const SECTIONS: usize = 9;

/// A string table under construction.
struct Strings(Vec<u8>);

impl Strings {
    fn new() -> Self {
        Self(alloc::vec![0])
    }
    fn add(&mut self, s: &str) -> u32 {
        let at = self.0.len() as u32;
        self.0.extend_from_slice(s.as_bytes());
        self.0.push(0);
        at
    }
}

struct Out(Vec<u8>);

impl Out {
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn align(&mut self, to: usize) -> usize {
        while !self.0.len().is_multiple_of(to) {
            self.0.push(0);
        }
        self.0.len()
    }
}

/// Builds the image for `machine` with `text` as its code, exporting
/// `symbols` under the version `version` (`LINUX_2.6` on x86_64,
/// `LINUX_2.6.39` on ARM64).
pub fn build(
    machine: u16,
    version: &str,
    text: &[u8],
    symbols: &[Symbol],
) -> Result<Vec<u8>, VdsoError> {
    if symbols.iter().any(|s| {
        s.offset
            .checked_add(s.size)
            .is_none_or(|end| end > text.len())
    }) {
        return Err(VdsoError::BadSymbol);
    }
    let count = symbols.len() + 1; // with the null symbol

    let mut dynstr = Strings::new();
    let soname = dynstr.add(SONAME);
    let version_name = dynstr.add(version);
    let names: Vec<u32> = symbols.iter().map(|s| dynstr.add(s.name)).collect();

    let mut shstr = Strings::new();
    let section_names: Vec<u32> = [
        ".hash",
        ".dynsym",
        ".dynstr",
        ".gnu.version",
        ".gnu.version_d",
        ".dynamic",
        ".text",
        ".shstrtab",
    ]
    .iter()
    .map(|n| shstr.add(n))
    .collect();

    let mut out = Out(Vec::with_capacity(IMAGE_SIZE));
    // The ELF header and the program headers are written last, over this.
    out.0.resize(64 + 2 * 56, 0);

    // .hash: buckets of chains of symbol indexes.
    let hash_at = out.align(8);
    let buckets = symbols.len().max(1);
    let mut bucket = alloc::vec![0u32; buckets];
    let mut chain = alloc::vec![0u32; count];
    for (i, s) in symbols.iter().enumerate() {
        let b = elf_hash(s.name.as_bytes()) as usize % buckets;
        chain[i + 1] = bucket[b];
        bucket[b] = i as u32 + 1;
    }
    out.u32(buckets as u32);
    out.u32(count as u32);
    bucket.iter().chain(&chain).for_each(|&w| out.u32(w));
    let hash_size = out.0.len() - hash_at;

    let dynsym_at = out.align(8);
    out.0.resize(dynsym_at + 24, 0);
    for (s, &name) in symbols.iter().zip(&names) {
        out.u32(name);
        out.0.push(0x12); // global function
        out.0.push(0);
        out.u16(TEXT_SECTION);
        out.u64((TEXT_OFFSET + s.offset) as u64);
        out.u64(s.size as u64);
    }
    let dynsym_size = out.0.len() - dynsym_at;

    let dynstr_at = out.0.len();
    out.0.extend_from_slice(&dynstr.0);

    // .gnu.version: the null symbol is local (0), the rest have version 2.
    let versym_at = out.align(2);
    out.u16(0);
    symbols.iter().for_each(|_| out.u16(2));
    let versym_size = out.0.len() - versym_at;

    // .gnu.version_d: the object itself (the base definition), then the
    // version the symbols carry.
    let verdef_at = out.align(8);
    for (index, flags, name, last) in [(1u16, 1u16, soname, false), (2, 0, version_name, true)] {
        let text = if index == 1 { SONAME } else { version };
        out.u16(1); // vd_version
        out.u16(flags);
        out.u16(index);
        out.u16(1); // one name
        out.u32(elf_hash(text.as_bytes()));
        out.u32(20); // the name follows
        out.u32(if last { 0 } else { 28 });
        out.u32(name);
        out.u32(0);
    }
    let verdef_size = out.0.len() - verdef_at;

    let dynamic_at = out.align(8);
    for (tag, value) in [
        (DT_HASH, hash_at),
        (DT_STRTAB, dynstr_at),
        (DT_SYMTAB, dynsym_at),
        (DT_STRSZ, dynstr.0.len()),
        (DT_SYMENT, 24),
        (DT_SONAME, soname as usize),
        (DT_VERSYM, versym_at),
        (DT_VERDEF, verdef_at),
        (DT_VERDEFNUM, 2),
        (DT_NULL, 0),
    ] {
        out.u64(tag);
        out.u64(value as u64);
    }
    let dynamic_size = out.0.len() - dynamic_at;

    let shstr_at = out.0.len();
    out.0.extend_from_slice(&shstr.0);

    if out.0.len() > TEXT_OFFSET {
        return Err(VdsoError::TooLarge);
    }
    out.0.resize(TEXT_OFFSET, 0);
    out.0.extend_from_slice(text);
    let sections_at = out.align(8);
    if sections_at + SECTIONS * 64 > IMAGE_SIZE {
        return Err(VdsoError::TooLarge);
    }

    // (name, type, flags, offset, size, link, info, alignment, entry size)
    let n = &section_names;
    #[allow(
        clippy::type_complexity,
        reason = "the columns of the table, named above"
    )]
    let table: [(u32, u32, u64, usize, usize, u32, u32, u64, u64); SECTIONS] = [
        (0, 0, 0, 0, 0, 0, 0, 0, 0),
        (n[0], SHT_HASH, SHF_ALLOC, hash_at, hash_size, 2, 0, 8, 4),
        (
            n[1],
            SHT_DYNSYM,
            SHF_ALLOC,
            dynsym_at,
            dynsym_size,
            3,
            1,
            8,
            24,
        ),
        (
            n[2],
            SHT_STRTAB,
            SHF_ALLOC,
            dynstr_at,
            dynstr.0.len(),
            0,
            0,
            1,
            0,
        ),
        (
            n[3],
            SHT_GNU_VERSYM,
            SHF_ALLOC,
            versym_at,
            versym_size,
            2,
            0,
            2,
            2,
        ),
        (
            n[4],
            SHT_GNU_VERDEF,
            SHF_ALLOC,
            verdef_at,
            verdef_size,
            3,
            2,
            8,
            0,
        ),
        (
            n[5],
            SHT_DYNAMIC,
            SHF_ALLOC,
            dynamic_at,
            dynamic_size,
            3,
            0,
            8,
            16,
        ),
        (
            n[6],
            SHT_PROGBITS,
            SHF_ALLOC | SHF_EXECINSTR,
            TEXT_OFFSET,
            text.len(),
            0,
            0,
            16,
            0,
        ),
        (n[7], SHT_STRTAB, 0, shstr_at, shstr.0.len(), 0, 0, 1, 0),
    ];
    for (name, kind, flags, offset, size, link, info, align, entsize) in table {
        out.u32(name);
        out.u32(kind);
        out.u64(flags);
        // The image is linked at address zero: addresses are offsets.
        out.u64(if flags & SHF_ALLOC != 0 {
            offset as u64
        } else {
            0
        });
        out.u64(offset as u64);
        out.u64(size as u64);
        out.u32(link);
        out.u32(info);
        out.u64(align);
        out.u64(entsize);
    }
    let total = out.0.len();

    let mut head = Out(Vec::with_capacity(176));
    head.0
        .extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    head.u16(3); // a shared object
    head.u16(machine);
    head.u32(1);
    head.u64(0); // no entry point
    head.u64(64); // program headers
    head.u64(sections_at as u64);
    head.u32(0);
    head.u16(64);
    head.u16(56);
    head.u16(2);
    head.u16(64);
    head.u16(SECTIONS as u16);
    head.u16(SECTIONS as u16 - 1);
    for (kind, flags, offset, size, align) in [
        (PT_LOAD, 5u32, 0, total, 0x1000u64),
        (PT_DYNAMIC, 4, dynamic_at, dynamic_size, 8),
    ] {
        head.u32(kind);
        head.u32(flags);
        head.u64(offset as u64);
        head.u64(offset as u64);
        head.u64(offset as u64);
        head.u64(size as u64);
        head.u64(size as u64);
        head.u64(align);
    }
    out.0[..head.0.len()].copy_from_slice(&head.0);
    Ok(out.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    fn u16_at(d: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([d[at], d[at + 1]])
    }
    fn u32_at(d: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(d[at..at + 4].try_into().unwrap())
    }
    fn u64_at(d: &[u8], at: usize) -> usize {
        u64::from_le_bytes(d[at..at + 8].try_into().unwrap()) as usize
    }
    fn cstr(d: &[u8], at: usize) -> &[u8] {
        &d[at..at + d[at..].iter().position(|&b| b == 0).unwrap()]
    }

    /// Finds a function the way musl, glibc and the Go runtime do: from
    /// the program headers to the dynamic section, through the hash table,
    /// checking the symbol's version against the version definitions.
    fn lookup(image: &[u8], name: &str, version: &str) -> Option<usize> {
        assert_eq!(&image[..4], b"\x7fELF");
        let (phoff, phnum) = (u64_at(image, 32), u16_at(image, 56) as usize);
        let (mut dynamic, mut base) = (None, None);
        for i in 0..phnum {
            let ph = phoff + i * 56;
            match u32_at(image, ph) {
                PT_LOAD if base.is_none() => {
                    base = Some(u64_at(image, ph + 8) - u64_at(image, ph + 16))
                }
                PT_DYNAMIC => dynamic = Some(u64_at(image, ph + 8)),
                _ => {}
            }
        }
        assert_eq!(base, Some(0));
        let (mut hash, mut strtab, mut symtab, mut versym, mut verdef) = (0, 0, 0, 0, 0);
        let mut at = dynamic?;
        loop {
            let (tag, value) = (u64_at(image, at) as u64, u64_at(image, at + 8));
            match tag {
                DT_NULL => break,
                DT_HASH => hash = value,
                DT_STRTAB => strtab = value,
                DT_SYMTAB => symtab = value,
                DT_VERSYM => versym = value,
                DT_VERDEF => verdef = value,
                _ => {}
            }
            at += 16;
        }
        // The index of the wanted version.
        let mut wanted = None;
        let mut def = verdef;
        loop {
            let (flags, index, aux, next) = (
                u16_at(image, def + 2),
                u16_at(image, def + 4),
                u32_at(image, def + 12) as usize,
                u32_at(image, def + 16) as usize,
            );
            if flags & 1 == 0
                && u32_at(image, def + 8) == elf_hash(version.as_bytes())
                && cstr(image, strtab + u32_at(image, def + aux) as usize) == version.as_bytes()
            {
                wanted = Some(index & 0x7fff);
            }
            if next == 0 {
                break;
            }
            def += next;
        }
        let nbucket = u32_at(image, hash) as usize;
        let mut i = u32_at(
            image,
            hash + 8 + 4 * (elf_hash(name.as_bytes()) as usize % nbucket),
        ) as usize;
        while i != 0 {
            let sym = symtab + i * 24;
            let (info, shndx) = (image[sym + 4], u16_at(image, sym + 6));
            if info == 0x12
                && shndx != 0
                && cstr(image, strtab + u32_at(image, sym) as usize) == name.as_bytes()
                && Some(u16_at(image, versym + i * 2) & 0x7fff) == wanted
            {
                return Some(u64_at(image, sym + 8));
            }
            i = u32_at(image, hash + 8 + 4 * nbucket + 4 * i) as usize;
        }
        None
    }

    const SYMBOLS: [Symbol; 4] = [
        Symbol {
            name: "__kernel_clock_gettime",
            offset: 0,
            size: 80,
        },
        Symbol {
            name: "__kernel_gettimeofday",
            offset: 80,
            size: 60,
        },
        Symbol {
            name: "__kernel_clock_getres",
            offset: 140,
            size: 40,
        },
        Symbol {
            name: "__kernel_rt_sigreturn",
            offset: 180,
            size: 8,
        },
    ];

    #[test]
    fn hashes_match_the_values_runtimes_hard_code() {
        // The Go runtime looks versions and symbols up by these constants.
        assert_eq!(elf_hash(b"LINUX_2.6"), 0x3ae75f6);
        assert_eq!(elf_hash(b"LINUX_2.6.39"), 0x75fcb89);
        assert_eq!(elf_hash(b"__vdso_clock_gettime"), 0xd35ec75);
        assert_eq!(elf_hash(b"__vdso_gettimeofday"), 0x315ca59);
        assert_eq!(elf_hash(b"__kernel_clock_gettime"), 0xb0cd725);
    }

    #[test]
    fn every_symbol_is_found_with_its_version_and_nothing_else_is() {
        let text = vec![0xaa; 200];
        let image = build(EM_AARCH64, "LINUX_2.6.39", &text, &SYMBOLS).unwrap();
        assert!(image.len() <= IMAGE_SIZE);
        assert_eq!(u16_at(&image, 18), EM_AARCH64);
        assert_eq!(&image[TEXT_OFFSET..TEXT_OFFSET + 200], &text[..]);
        for s in &SYMBOLS {
            assert_eq!(
                lookup(&image, s.name, "LINUX_2.6.39"),
                Some(TEXT_OFFSET + s.offset),
                "{}",
                s.name
            );
        }
        assert_eq!(lookup(&image, "__kernel_getcpu", "LINUX_2.6.39"), None);
        assert_eq!(lookup(&image, "__kernel_clock_gettime", "LINUX_2.6"), None);
        assert_eq!(lookup(&image, "__kernel_clock_gettime", SONAME), None);
        // Set JK_VDSO_DUMP to a path to inspect the image with readelf.
        if let Ok(path) = std::env::var("JK_VDSO_DUMP") {
            std::fs::write(path, &image).unwrap();
        }
    }

    #[test]
    fn many_symbols_share_buckets_and_are_all_found() {
        let names: std::vec::Vec<std::string::String> = (0..64)
            .map(|i| std::format!("__vdso_function_{i}"))
            .collect();
        let symbols: std::vec::Vec<Symbol> = names
            .iter()
            .enumerate()
            .map(|(i, name)| Symbol {
                name,
                offset: i * 4,
                size: 4,
            })
            .collect();
        // Too many for the space before the code.
        assert!(matches!(
            build(EM_X86_64, "LINUX_2.6", &[0; 256], &symbols),
            Err(VdsoError::TooLarge)
        ));
        let image = build(EM_X86_64, "LINUX_2.6", &[0; 256], &symbols[..12]).unwrap();
        for s in &symbols[..12] {
            assert_eq!(
                lookup(&image, s.name, "LINUX_2.6"),
                Some(TEXT_OFFSET + s.offset)
            );
        }
        assert_eq!(lookup(&image, symbols[12].name, "LINUX_2.6"), None);
    }

    #[test]
    fn code_that_does_not_fit_and_symbols_outside_it_are_refused() {
        assert!(matches!(
            build(EM_X86_64, "LINUX_2.6", &[0; IMAGE_SIZE - TEXT_OFFSET], &[]),
            Err(VdsoError::TooLarge)
        ));
        assert!(matches!(
            build(
                EM_X86_64,
                "LINUX_2.6",
                &[0; 16],
                &[Symbol {
                    name: "f",
                    offset: 8,
                    size: 9
                }]
            ),
            Err(VdsoError::BadSymbol)
        ));
        assert!(matches!(
            build(
                EM_X86_64,
                "LINUX_2.6",
                &[0; 16],
                &[Symbol {
                    name: "f",
                    offset: usize::MAX,
                    size: 2
                }]
            ),
            Err(VdsoError::BadSymbol)
        ));
        assert!(build(EM_X86_64, "LINUX_2.6", &[], &[]).is_ok());
    }
}

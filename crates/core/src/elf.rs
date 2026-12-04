//! ELF64 reader for the programs the kernel loads.
//!
//! A program image comes from an image somebody else built, so nothing in
//! it is trusted: every offset is checked against the bytes at hand and the
//! segments are validated before the loader maps anything.

/// Why an image was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    /// Shorter than its headers say.
    Truncated,
    /// Not an ELF file.
    BadMagic,
    /// Not 64-bit little-endian, or an unknown ELF version.
    BadFormat,
    /// Built for another architecture.
    WrongMachine,
    /// Neither an executable nor a position-independent executable.
    NotExecutable,
    /// A program header is inconsistent (sizes, alignment, overflow).
    BadSegment,
}

/// The architecture an image was built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Machine {
    X86_64,
    Aarch64,
}

impl Machine {
    const fn id(self) -> u16 {
        match self {
            Machine::X86_64 => 62,
            Machine::Aarch64 => 183,
        }
    }
}

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_INTERP: u32 = 3;
pub const PT_PHDR: u32 = 6;
pub const PT_TLS: u32 = 7;
pub const PT_GNU_STACK: u32 = 0x6474_e551;

pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;
/// More program headers than any real program has; a bound on the loader's work.
pub const MAX_PHDRS: usize = 128;

/// One program header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub file_size: u64,
    pub mem_size: u64,
    pub align: u64,
}

/// The header of an ELF image and where its program headers are.
#[derive(Debug, Clone, Copy)]
pub struct Elf {
    /// `true` for a position-independent image (`ET_DYN`), which the loader
    /// may place anywhere.
    pub pie: bool,
    /// Entry point, before any load bias.
    pub entry: u64,
    /// File offset of the program header table.
    pub phoff: u64,
    /// Number of program headers.
    pub phnum: usize,
}

fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from(u32_at(b, off)) | (u64::from(u32_at(b, off + 4)) << 32)
}

impl Elf {
    /// Bytes of the file the caller must have to parse the ELF header.
    pub const HEADER_SIZE: usize = EHDR_SIZE;

    /// Parses the ELF header at the start of `header`.
    pub fn parse(header: &[u8], machine: Machine) -> Result<Self, ElfError> {
        let h = header.get(..EHDR_SIZE).ok_or(ElfError::Truncated)?;
        if &h[..4] != b"\x7fELF" {
            return Err(ElfError::BadMagic);
        }
        // 64-bit, little-endian, version 1, headers of the sizes this reads.
        if h[4] != 2
            || h[5] != 1
            || h[6] != 1
            || u32_at(h, 20) != 1
            || u16_at(h, 54) as usize != PHDR_SIZE
        {
            return Err(ElfError::BadFormat);
        }
        if u16_at(h, 18) != machine.id() {
            return Err(ElfError::WrongMachine);
        }
        let pie = match u16_at(h, 16) {
            2 => false,
            3 => true,
            _ => return Err(ElfError::NotExecutable),
        };
        let phnum = u16_at(h, 56) as usize;
        if phnum == 0 || phnum > MAX_PHDRS {
            return Err(ElfError::BadSegment);
        }
        Ok(Self {
            pie,
            entry: u64_at(h, 24),
            phoff: u64_at(h, 32),
            phnum,
        })
    }

    /// Bytes the program header table takes in the file.
    pub fn phdr_bytes(&self) -> usize {
        self.phnum * PHDR_SIZE
    }

    /// Decodes the program headers from `table`, the `phdr_bytes()` bytes at
    /// file offset `phoff`, checking each loadable segment against
    /// `file_len` and against address overflow.
    pub fn segments<'a>(
        &self,
        table: &'a [u8],
        file_len: u64,
    ) -> Result<impl Iterator<Item = Segment> + use<'a>, ElfError> {
        let table = table.get(..self.phdr_bytes()).ok_or(ElfError::Truncated)?;
        let decode = |p: &[u8]| Segment {
            kind: u32_at(p, 0),
            flags: u32_at(p, 4),
            offset: u64_at(p, 8),
            vaddr: u64_at(p, 16),
            file_size: u64_at(p, 32),
            mem_size: u64_at(p, 40),
            align: u64_at(p, 48),
        };
        for s in table.chunks_exact(PHDR_SIZE).map(decode) {
            if s.kind != PT_LOAD && s.kind != PT_INTERP && s.kind != PT_TLS {
                continue;
            }
            let in_file = s
                .offset
                .checked_add(s.file_size)
                .is_some_and(|end| end <= file_len);
            let in_memory = s.vaddr.checked_add(s.mem_size).is_some();
            // A loadable segment must keep file offset and address congruent
            // modulo the page size, or it cannot be mapped from the file.
            let congruent = s.kind != PT_LOAD || (s.offset % 4096 == s.vaddr % 4096);
            if !in_file || !in_memory || s.file_size > s.mem_size || !congruent {
                return Err(ElfError::BadSegment);
            }
        }
        Ok(table.chunks_exact(PHDR_SIZE).map(decode))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    /// A minimal well-formed image: one loadable segment.
    pub(crate) fn sample(machine: u16, kind: u16) -> Vec<u8> {
        let mut f = vec![0u8; 0x200];
        f[..4].copy_from_slice(b"\x7fELF");
        f[4] = 2;
        f[5] = 1;
        f[6] = 1;
        f[16..18].copy_from_slice(&kind.to_le_bytes());
        f[18..20].copy_from_slice(&machine.to_le_bytes());
        f[20..24].copy_from_slice(&1u32.to_le_bytes());
        f[24..32].copy_from_slice(&0x40_1000u64.to_le_bytes());
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[54..56].copy_from_slice(&56u16.to_le_bytes());
        f[56..58].copy_from_slice(&1u16.to_le_bytes());
        let p = &mut f[64..120];
        p[0..4].copy_from_slice(&PT_LOAD.to_le_bytes());
        p[4..8].copy_from_slice(&(PF_R | PF_X).to_le_bytes());
        p[8..16].copy_from_slice(&0x100u64.to_le_bytes());
        p[16..24].copy_from_slice(&0x40_1100u64.to_le_bytes());
        p[32..40].copy_from_slice(&0x100u64.to_le_bytes());
        p[40..48].copy_from_slice(&0x300u64.to_le_bytes());
        p[48..56].copy_from_slice(&0x1000u64.to_le_bytes());
        f
    }

    fn segments(f: &[u8]) -> Result<Vec<Segment>, ElfError> {
        let elf = Elf::parse(f, Machine::X86_64)?;
        let table = f.get(elf.phoff as usize..).ok_or(ElfError::Truncated)?;
        Ok(elf.segments(table, f.len() as u64)?.collect())
    }

    #[test]
    fn parses_a_static_executable() {
        let f = sample(62, 2);
        let elf = Elf::parse(&f, Machine::X86_64).unwrap();
        assert!(!elf.pie);
        assert_eq!(elf.entry, 0x40_1000);
        let segs = segments(&f).unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(
            (segs[0].vaddr, segs[0].file_size, segs[0].mem_size),
            (0x40_1100, 0x100, 0x300)
        );
        assert!(Elf::parse(&sample(62, 3), Machine::X86_64).unwrap().pie);
    }

    #[test]
    fn rejects_what_it_cannot_run() {
        assert_eq!(
            Elf::parse(&sample(62, 2)[..40], Machine::X86_64).err(),
            Some(ElfError::Truncated)
        );
        assert_eq!(
            Elf::parse(&sample(183, 2), Machine::X86_64).err(),
            Some(ElfError::WrongMachine)
        );
        assert_eq!(
            Elf::parse(&sample(62, 1), Machine::X86_64).err(),
            Some(ElfError::NotExecutable)
        );
        let mut f = sample(62, 2);
        f[0] = 0;
        assert_eq!(
            Elf::parse(&f, Machine::X86_64).err(),
            Some(ElfError::BadMagic)
        );
        let mut f = sample(62, 2);
        f[4] = 1;
        assert_eq!(
            Elf::parse(&f, Machine::X86_64).err(),
            Some(ElfError::BadFormat)
        );
    }

    #[test]
    fn rejects_inconsistent_segments() {
        // File range past the end of the file.
        let mut f = sample(62, 2);
        f[64 + 32..64 + 40].copy_from_slice(&0x1000u64.to_le_bytes());
        f[64 + 40..64 + 48].copy_from_slice(&0x1000u64.to_le_bytes());
        assert_eq!(segments(&f).err(), Some(ElfError::BadSegment));
        // More bytes in the file than in memory.
        let mut f = sample(62, 2);
        f[64 + 40..64 + 48].copy_from_slice(&0x10u64.to_le_bytes());
        assert_eq!(segments(&f).err(), Some(ElfError::BadSegment));
        // Address range that wraps.
        let mut f = sample(62, 2);
        f[64 + 16..64 + 24].copy_from_slice(&0xffff_ffff_ffff_f100u64.to_le_bytes());
        f[64 + 40..64 + 48].copy_from_slice(&0x1000u64.to_le_bytes());
        assert_eq!(segments(&f).err(), Some(ElfError::BadSegment));
        // Offset and address not congruent modulo the page size.
        let mut f = sample(62, 2);
        f[64 + 8..64 + 16].copy_from_slice(&0x80u64.to_le_bytes());
        assert_eq!(segments(&f).err(), Some(ElfError::BadSegment));
        // No program headers, or a table that runs off the file.
        let mut f = sample(62, 2);
        f[56..58].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(segments(&f).err(), Some(ElfError::BadSegment));
        let mut f = sample(62, 2);
        f[56..58].copy_from_slice(&100u16.to_le_bytes());
        assert_eq!(segments(&f).err(), Some(ElfError::Truncated));
    }

    /// No corruption of the image may make the reader panic.
    #[test]
    fn survives_every_single_byte_corruption() {
        let f = sample(62, 2);
        for i in 0..120 {
            for flip in [0x01u8, 0x80, 0xff] {
                let mut bad = f.clone();
                bad[i] ^= flip;
                let _ = segments(&bad);
            }
        }
    }
}

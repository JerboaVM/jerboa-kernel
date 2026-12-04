//! File metadata as the `stat` family of system calls returns it.

use super::syscalls::Arch;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFSOCK: u32 = 0o140000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFIFO: u32 = 0o010000;

/// What the kernel knows about a file. Times are nanoseconds since the
/// Unix epoch.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    /// File type and permission bits.
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    /// Device number of a character or block device (`makedev` encoding).
    pub rdev: u64,
    pub size: u64,
    pub blksize: u32,
    /// Size on disk in 512-byte units.
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

/// Size of `struct stat` on the largest architecture.
pub const STAT_MAX: usize = 144;
/// Size of `struct statx`.
pub const STATX_SIZE: usize = 256;

fn put(out: &mut [u8], at: usize, value: u64, width: usize) {
    out[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
}

fn put_time(out: &mut [u8], at: usize, ns: u64) {
    put(out, at, ns / 1_000_000_000, 8);
    put(out, at + 8, ns % 1_000_000_000, 8);
}

/// Linux's device number encoding.
pub const fn makedev(major: u32, minor: u32) -> u64 {
    let (major, minor) = (major as u64, minor as u64);
    ((major & 0xffff_f000) << 32)
        | ((major & 0xfff) << 8)
        | ((minor & 0xffff_ff00) << 12)
        | (minor & 0xff)
}

const fn major(dev: u64) -> u32 {
    (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0xfff)) as u32
}

const fn minor(dev: u64) -> u32 {
    (((dev >> 12) & 0xffff_ff00) | (dev & 0xff)) as u32
}

impl Stat {
    /// Encodes `struct stat` for `arch` into `out` and returns its length.
    pub fn encode(&self, arch: Arch, out: &mut [u8; STAT_MAX]) -> usize {
        out.fill(0);
        put(out, 0, self.dev, 8);
        put(out, 8, self.ino, 8);
        match arch {
            Arch::X86_64 => {
                put(out, 16, u64::from(self.nlink), 8);
                put(out, 24, u64::from(self.mode), 4);
                put(out, 28, u64::from(self.uid), 4);
                put(out, 32, u64::from(self.gid), 4);
                put(out, 40, self.rdev, 8);
                put(out, 48, self.size, 8);
                put(out, 56, u64::from(self.blksize), 8);
                put(out, 64, self.blocks, 8);
            }
            Arch::Aarch64 => {
                put(out, 16, u64::from(self.mode), 4);
                put(out, 20, u64::from(self.nlink), 4);
                put(out, 24, u64::from(self.uid), 4);
                put(out, 28, u64::from(self.gid), 4);
                put(out, 32, self.rdev, 8);
                put(out, 48, self.size, 8);
                put(out, 56, u64::from(self.blksize), 4);
                put(out, 64, self.blocks, 8);
            }
        }
        put_time(out, 72, self.atime);
        put_time(out, 88, self.mtime);
        put_time(out, 104, self.ctime);
        match arch {
            Arch::X86_64 => 144,
            Arch::Aarch64 => 128,
        }
    }

    /// Encodes `struct statx`, the same on every architecture.
    pub fn encode_statx(&self, out: &mut [u8; STATX_SIZE]) {
        /// STATX_BASIC_STATS: every field `stat` has.
        const BASIC: u64 = 0x7ff;
        out.fill(0);
        put(out, 0, BASIC, 4);
        put(out, 4, u64::from(self.blksize), 4);
        put(out, 16, u64::from(self.nlink), 4);
        put(out, 20, u64::from(self.uid), 4);
        put(out, 24, u64::from(self.gid), 4);
        put(out, 28, u64::from(self.mode), 2);
        put(out, 32, self.ino, 8);
        put(out, 40, self.size, 8);
        put(out, 48, self.blocks, 8);
        for (at, ns) in [(64, self.atime), (96, self.ctime), (112, self.mtime)] {
            put(out, at, ns / 1_000_000_000, 8);
            put(out, at + 8, ns % 1_000_000_000, 4);
        }
        put(out, 128, u64::from(major(self.rdev)), 4);
        put(out, 132, u64::from(minor(self.rdev)), 4);
        put(out, 136, u64::from(major(self.dev)), 4);
        put(out, 140, u64::from(minor(self.dev)), 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Stat {
        Stat {
            dev: makedev(8, 1),
            ino: 42,
            mode: S_IFREG | 0o644,
            nlink: 2,
            uid: 1000,
            gid: 100,
            rdev: makedev(1, 3),
            size: 0x1_0000_0001,
            blksize: 4096,
            blocks: 16,
            atime: 1_700_000_000_123_456_789,
            mtime: 1_700_000_001_000_000_001,
            ctime: 1_700_000_002_999_999_999,
        }
    }

    fn u64_at(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn x86_64_layout() {
        let mut out = [0xffu8; STAT_MAX];
        assert_eq!(sample().encode(Arch::X86_64, &mut out), 144);
        assert_eq!(u64_at(&out, 8), 42);
        assert_eq!(
            u64_at(&out, 16),
            2,
            "st_nlink is 64 bits and comes before st_mode"
        );
        assert_eq!(u32_at(&out, 24), S_IFREG | 0o644);
        assert_eq!(u32_at(&out, 28), 1000);
        assert_eq!(u32_at(&out, 32), 100);
        assert_eq!(u64_at(&out, 48), 0x1_0000_0001);
        assert_eq!(u64_at(&out, 56), 4096);
        assert_eq!(u64_at(&out, 72), 1_700_000_000);
        assert_eq!(u64_at(&out, 80), 123_456_789);
        assert_eq!(u64_at(&out, 104), 1_700_000_002);
        assert_eq!(&out[120..], &[0; 24], "padding is cleared, not leaked");
    }

    #[test]
    fn aarch64_layout() {
        let mut out = [0xffu8; STAT_MAX];
        assert_eq!(sample().encode(Arch::Aarch64, &mut out), 128);
        assert_eq!(
            u32_at(&out, 16),
            S_IFREG | 0o644,
            "st_mode comes before st_nlink"
        );
        assert_eq!(u32_at(&out, 20), 2);
        assert_eq!(u64_at(&out, 32), makedev(1, 3));
        assert_eq!(u64_at(&out, 48), 0x1_0000_0001);
        assert_eq!(u32_at(&out, 56), 4096);
        assert_eq!(u64_at(&out, 88), 1_700_000_001);
        assert_eq!(u64_at(&out, 96), 1);
    }

    #[test]
    fn statx_layout() {
        let mut out = [0xffu8; STATX_SIZE];
        sample().encode_statx(&mut out);
        assert_eq!(u32_at(&out, 0), 0x7ff);
        assert_eq!(
            u16::from_le_bytes([out[28], out[29]]),
            (S_IFREG | 0o644) as u16
        );
        assert_eq!(u64_at(&out, 40), 0x1_0000_0001);
        assert_eq!(u64_at(&out, 112), 1_700_000_001);
        assert_eq!(u32_at(&out, 120), 1);
        assert_eq!((u32_at(&out, 128), u32_at(&out, 132)), (1, 3));
        assert_eq!((u32_at(&out, 136), u32_at(&out, 140)), (8, 1));
    }

    #[test]
    fn device_numbers_round_trip() {
        for (ma, mi) in [
            (0, 0),
            (1, 3),
            (8, 1),
            (259, 65_536),
            (0xfff, 0xff),
            (0x12345, 0xabcdef),
        ] {
            let dev = makedev(ma, mi);
            assert_eq!((major(dev), minor(dev)), (ma, mi));
        }
    }
}

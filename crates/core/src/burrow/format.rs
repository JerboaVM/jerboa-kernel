//! The on-disk format of Burrow, version 1.
//!
//! Everything is little-endian. A block is 4 KiB. `docs/BURROW.md` is the
//! description for people; this file is the description the code follows,
//! and the two are changed together.
//!
//! Every decoder here takes bytes that may have been written by anything,
//! so it checks what it reads and never indexes with a value from the disk
//! before bounding it.

use alloc::vec::Vec;

/// Bytes in a block.
pub const BLOCK: usize = 4096;
/// Sectors in a block.
pub const BLOCK_SECTORS: u64 = (BLOCK / crate::block::SECTOR) as u64;
/// Bits in a bitmap block.
pub const BITS_PER_BLOCK: u64 = (BLOCK * 8) as u64;

/// The two copies of the superblock.
pub const SUPER_BLOCKS: [u64; 2] = [0, 1];
/// The root block: the state that changes and is journaled.
pub const ROOT_BLOCK: u64 = 2;
/// The first bitmap block.
pub const BITMAP_START: u64 = 3;

pub const SUPER_MAGIC: [u8; 8] = *b"BURROWFS";
pub const VERSION: u32 = 1;
pub const ROOT_MAGIC: u32 = 0x544f_5242; // "BROT"
pub const NODE_MAGIC: u32 = 0x5458_4542; // "BEXT"
pub const DIR_MAGIC: u32 = 0x5249_4442; // "BDIR"
pub const JOURNAL_MAGIC: u32 = 0x4c4e_4a42; // "BJNL"
pub const DESC_MAGIC: u32 = 0x4458_5442; // "BTXD"
pub const COMMIT_MAGIC: u32 = 0x4358_5442; // "BTXC"
pub const MINI_MAGIC: u32 = 0x4d58_5442; // "BTXM"

/// Bytes of an inode on disk.
pub const INODE_SIZE: usize = 256;
/// Inodes in a block of the inode file.
pub const INODES_PER_BLOCK: u32 = (BLOCK / INODE_SIZE) as u32;
/// Bytes of an inode that hold the extent root or a symlink's target.
pub const INODE_BODY: usize = 152;
/// Inode 0 does not exist; inode 1 is the inode file itself.
pub const INODE_FILE: u32 = 1;
/// The root directory.
pub const ROOT_INODE: u32 = 2;

/// Longest name of a directory entry.
pub const NAME_MAX: usize = 255;
/// Bytes of an extent or index entry.
pub const ENTRY_SIZE: usize = 16;
/// Entries in the extent root inside an inode.
pub const ROOT_ENTRIES: usize = (INODE_BODY - 8) / ENTRY_SIZE;
/// Entries in an extent node block.
pub const NODE_ENTRIES: usize = (BLOCK - 16) / ENTRY_SIZE;
/// The longest extent. The top bit of the length is reserved for
/// "allocated but never written", which version 1 does not produce.
pub const EXTENT_MAX: u32 = 1 << 30;
/// Depth an extent tree may reach: enough for 2^32 blocks many times over,
/// and a bound for the walk over a corrupted tree.
pub const DEPTH_MAX: u16 = 6;
/// The largest file, in blocks: logical block numbers are 32 bits.
pub const FILE_BLOCKS_MAX: u64 = u32::MAX as u64;
/// Block numbers a journal descriptor block lists.
pub const DESC_TARGETS: usize = (BLOCK - 32) / 8;

/// File types, as the upper bits of `mode` (the values Linux uses).
pub const S_IFMT: u16 = 0o170000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFLNK: u16 = 0o120000;
pub const S_IFIFO: u16 = 0o010000;
pub const S_IFSOCK: u16 = 0o140000;
pub const S_IFCHR: u16 = 0o020000;
pub const S_IFBLK: u16 = 0o060000;

/// Inode flag: the body holds the symlink target, not an extent root.
pub const INODE_INLINE: u16 = 1;

/// Tables for CRC-32C eight bytes at a time: `table[k][b]` is the CRC of
/// byte `b` followed by `k` zero bytes.
const fn crc_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82f6_3b78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let before = tables[k - 1][i];
            tables[k][i] = tables[0][(before & 0xff) as usize] ^ (before >> 8);
            i += 1;
        }
        k += 1;
    }
    tables
}

static CRC_TABLES: [[u32; 256]; 8] = crc_tables();

/// CRC-32C (Castagnoli) of `data`, continuing from `crc` (0 to start).
///
/// Every inode read and written and every metadata block committed goes
/// through here, so it takes eight bytes a step: a byte at a time it was
/// most of the cost of a `stat`.
pub fn crc32c(crc: u32, data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut crc = !crc;
    let mut words = data.chunks_exact(8);
    for word in &mut words {
        let low = crc ^ u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        crc = t[7][(low & 0xff) as usize]
            ^ t[6][((low >> 8) & 0xff) as usize]
            ^ t[5][((low >> 16) & 0xff) as usize]
            ^ t[4][(low >> 24) as usize]
            ^ t[3][word[4] as usize]
            ^ t[2][word[5] as usize]
            ^ t[1][word[6] as usize]
            ^ t[0][word[7] as usize];
    }
    for byte in words.remainder() {
        crc = t[0][((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// SipHash-2-4, a keyed 64-bit hash: the checksum of a journal
/// transaction.
///
/// Not CRC-32C on purpose. An inode ends with the CRC-32C of what precedes
/// it, and the CRC of "a message followed by its own CRC" does not depend
/// on the message. A CRC-32C over a block of inodes is therefore blind to
/// what the inodes say: a transaction whose inode block was torn by a
/// crash, leaving some inodes old and some new, would pass. The crash
/// bench found exactly that.
pub struct SipHash {
    v: [u64; 4],
    tail: [u8; 8],
    tail_len: usize,
    len: u64,
}

impl SipHash {
    pub fn new(key: &[u8; 16]) -> Self {
        let k0 = get_u64(key, 0);
        let k1 = get_u64(key, 8);
        Self {
            v: [
                k0 ^ 0x736f_6d65_7073_6575,
                k1 ^ 0x646f_7261_6e64_6f6d,
                k0 ^ 0x6c79_6765_6e65_7261,
                k1 ^ 0x7465_6462_7974_6573,
            ],
            tail: [0; 8],
            tail_len: 0,
            len: 0,
        }
    }

    fn round(v: &mut [u64; 4]) {
        v[0] = v[0].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(13) ^ v[0];
        v[0] = v[0].rotate_left(32);
        v[2] = v[2].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(16) ^ v[2];
        v[0] = v[0].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(21) ^ v[0];
        v[2] = v[2].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(17) ^ v[2];
        v[2] = v[2].rotate_left(32);
    }

    fn word(&mut self, m: u64) {
        self.v[3] ^= m;
        Self::round(&mut self.v);
        Self::round(&mut self.v);
        self.v[0] ^= m;
    }

    pub fn write(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        if self.tail_len > 0 {
            let take = (8 - self.tail_len).min(data.len());
            self.tail[self.tail_len..self.tail_len + take].copy_from_slice(&data[..take]);
            self.tail_len += take;
            data = &data[take..];
            if self.tail_len < 8 {
                return;
            }
            self.word(u64::from_le_bytes(self.tail));
            self.tail_len = 0;
        }
        let mut words = data.chunks_exact(8);
        for chunk in &mut words {
            self.word(get_u64(chunk, 0));
        }
        let rest = words.remainder();
        self.tail[..rest.len()].copy_from_slice(rest);
        self.tail_len = rest.len();
    }

    pub fn finish(mut self) -> u64 {
        let mut last = [0u8; 8];
        last[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
        last[7] = self.len as u8;
        self.word(u64::from_le_bytes(last));
        self.v[2] ^= 0xff;
        for _ in 0..4 {
            Self::round(&mut self.v);
        }
        self.v[0] ^ self.v[1] ^ self.v[2] ^ self.v[3]
    }
}

pub fn get_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn get_u64(b: &[u8], at: usize) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(raw)
}

pub fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

pub fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

pub fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// The checksum of a metadata block whose checksum field is at bytes 4..8:
/// computed with that field as zero.
pub fn block_crc(block: &[u8]) -> u32 {
    let crc = crc32c(0, &block[..4]);
    let crc = crc32c(crc, &[0; 4]);
    crc32c(crc, &block[8..])
}

/// Writes the checksum of a metadata block into its bytes 4..8.
pub fn seal(block: &mut [u8]) {
    let crc = block_crc(block);
    put_u32(block, 4, crc);
}

/// Whether a metadata block has the magic and the checksum it should.
pub fn sealed(block: &[u8], magic: u32) -> bool {
    get_u32(block, 0) == magic
        && sum_matches(u64::from(get_u32(block, 4)), || u64::from(block_crc(block)))
}

/// Whether a checksum read from the disk is the one computed. Under a
/// fuzzer every checksum matches: it cannot guess one, and the code that
/// runs after a checksum matched is what it is there to reach. A disk
/// whose blocks carry valid checksums over wrong contents is what a bug
/// in a writer leaves.
pub fn sum_matches(stored: u64, computed: impl FnOnce() -> u64) -> bool {
    cfg!(fuzzing) || stored == computed()
}

/// The superblock: the geometry of the file system. Written by `format`
/// and never again, in two copies, each in the first sector of its block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    /// Size of the file system in blocks.
    pub blocks: u64,
    pub bitmap_blocks: u64,
    pub journal_start: u64,
    pub journal_blocks: u64,
    pub uuid: [u8; 16],
    /// Up to 32 bytes, padded with zeros.
    pub label: [u8; 32],
    pub created_ns: u64,
    /// Features a reader must know to mount at all.
    pub incompat: u32,
    /// Features a reader must know to write.
    pub ro_compat: u32,
}

impl Superblock {
    pub fn encode(&self) -> [u8; 512] {
        let mut b = [0u8; 512];
        b[..8].copy_from_slice(&SUPER_MAGIC);
        put_u32(&mut b, 8, VERSION);
        put_u32(&mut b, 12, BLOCK as u32);
        put_u64(&mut b, 16, self.blocks);
        put_u64(&mut b, 24, self.bitmap_blocks);
        put_u64(&mut b, 32, self.journal_start);
        put_u64(&mut b, 40, self.journal_blocks);
        b[48..64].copy_from_slice(&self.uuid);
        b[64..96].copy_from_slice(&self.label);
        put_u64(&mut b, 96, self.created_ns);
        put_u32(&mut b, 104, self.incompat);
        put_u32(&mut b, 108, self.ro_compat);
        let crc = crc32c(0, &b[..508]);
        put_u32(&mut b, 508, crc);
        b
    }

    /// Decodes a superblock for a device of `device_blocks` blocks and
    /// checks that the regions it describes exist and do not overlap.
    pub fn decode(b: &[u8], device_blocks: u64) -> Result<Self, &'static str> {
        if b.len() < 512 || b[..8] != SUPER_MAGIC {
            return Err("not a Burrow file system");
        }
        if !sum_matches(u64::from(get_u32(b, 508)), || {
            u64::from(crc32c(0, &b[..508]))
        }) {
            return Err("the superblock's checksum is wrong");
        }
        if get_u32(b, 8) != VERSION || get_u32(b, 12) != BLOCK as u32 {
            return Err("a version of the format this code does not read");
        }
        let mut sb = Self {
            blocks: get_u64(b, 16),
            bitmap_blocks: get_u64(b, 24),
            journal_start: get_u64(b, 32),
            journal_blocks: get_u64(b, 40),
            uuid: [0; 16],
            label: [0; 32],
            created_ns: get_u64(b, 96),
            incompat: get_u32(b, 104),
            ro_compat: get_u32(b, 108),
        };
        sb.uuid.copy_from_slice(&b[48..64]);
        sb.label.copy_from_slice(&b[64..96]);
        if sb.incompat != 0 {
            return Err("the file system uses a feature this code does not know");
        }
        if sb.blocks > device_blocks {
            return Err("the file system is larger than its device");
        }
        let bitmap_need = sb.blocks.div_ceil(BITS_PER_BLOCK);
        let journal_end = sb.journal_start.checked_add(sb.journal_blocks);
        if sb.bitmap_blocks != bitmap_need
            || sb.journal_start != BITMAP_START + sb.bitmap_blocks
            || sb.journal_blocks < JOURNAL_MIN
            || journal_end.is_none_or(|end| end >= sb.blocks)
        {
            return Err("the superblock describes an impossible layout");
        }
        Ok(sb)
    }

    /// The first block after the fixed regions.
    pub fn data_start(&self) -> u64 {
        self.journal_start + self.journal_blocks
    }
}

/// The smallest journal: its header and room for a few transactions.
pub const JOURNAL_MIN: u64 = 64;
/// The largest journal `format` makes: 64 MiB.
pub const JOURNAL_MAX: u64 = 16384;

/// The journal `format` gives a file system of `blocks` blocks.
pub fn journal_blocks_for(blocks: u64) -> u64 {
    (blocks / 64).clamp(JOURNAL_MIN, JOURNAL_MAX)
}

/// An entry of an extent tree: an extent in a leaf, a child in an index
/// node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// First logical block the entry covers.
    pub key: u32,
    /// Length in blocks of an extent; zero in an index entry.
    pub len: u32,
    /// First physical block of the extent, or the block of the child node.
    pub ptr: u64,
}

impl Entry {
    fn decode(b: &[u8]) -> Self {
        Self {
            key: get_u32(b, 0),
            len: get_u32(b, 4),
            ptr: get_u64(b, 8),
        }
    }

    fn encode(&self, b: &mut [u8]) {
        put_u32(b, 0, self.key);
        put_u32(b, 4, self.len);
        put_u64(b, 8, self.ptr);
    }

    /// Checks what an entry of a node at `depth` must satisfy by itself.
    fn check(&self, depth: u16, fs_blocks: u64) -> Result<(), &'static str> {
        if depth > 0 {
            if self.ptr >= fs_blocks {
                return Err("an index entry points outside the file system");
            }
            return Ok(());
        }
        if self.len == 0 || self.len > EXTENT_MAX {
            return Err("an extent has an impossible length");
        }
        if u64::from(self.key) + u64::from(self.len) > FILE_BLOCKS_MAX + 1 {
            return Err("an extent ends past the largest file");
        }
        if self
            .ptr
            .checked_add(u64::from(self.len))
            .is_none_or(|last| last > fs_blocks)
        {
            return Err("an extent points outside the file system");
        }
        Ok(())
    }
}

/// One step of a search down an extent tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// In a leaf, the last extent that starts at or before the block. In
    /// an index node, the child to go down: `None` only in an empty node.
    pub entry: Option<Entry>,
    /// The key of the entry after it: nothing under `entry` reaches it.
    pub next: Option<u32>,
}

/// Among `count` entries in key order, the one a search for `block`
/// follows and the one after it. In an index node a block before every
/// key goes down the first child.
fn pick(
    count: usize,
    key: impl Fn(usize) -> u32,
    block: u32,
    leaf: bool,
) -> (Option<usize>, usize) {
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = low + (high - low) / 2;
        if key(middle) <= block {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let at = if leaf {
        low.checked_sub(1)
    } else if count == 0 {
        None
    } else {
        Some(low.saturating_sub(1))
    };
    (at, at.map_or(low, |i| i + 1))
}

/// A node of an extent tree in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// 0 for a leaf.
    pub depth: u16,
    pub entries: Vec<Entry>,
}

impl Node {
    pub fn empty() -> Self {
        Self {
            depth: 0,
            entries: Vec::new(),
        }
    }

    /// Checks what every node must satisfy whatever wrote it: a bounded
    /// depth, keys in order, extents of a legal length that do not overlap
    /// and stay inside the file system.
    fn validate(&self, fs_blocks: u64) -> Result<(), &'static str> {
        if self.depth > DEPTH_MAX {
            return Err("an extent tree is deeper than the format allows");
        }
        let mut end = 0u64;
        for (i, e) in self.entries.iter().enumerate() {
            e.check(self.depth, fs_blocks)?;
            if i > 0 && u64::from(e.key) < end {
                return Err(if self.depth == 0 {
                    "two extents overlap"
                } else {
                    "an index node's keys are out of order"
                });
            }
            end = u64::from(e.key) + u64::from(e.len.max(1));
        }
        Ok(())
    }

    /// Where a search for logical block `block` goes from this node.
    pub fn step(&self, block: u32) -> Step {
        let (at, next) = pick(
            self.entries.len(),
            |i| self.entries[i].key,
            block,
            self.depth == 0,
        );
        Step {
            entry: at.map(|i| self.entries[i]),
            next: self.entries.get(next).map(|e| e.key),
        }
    }

    /// [`Node::step`] in a node block, without decoding the node: a search
    /// reads the few entries it compares and checks the one it follows.
    /// The checksum of the block is the caller's to have verified.
    pub fn step_in_block(
        bytes: &[u8],
        owner: u32,
        depth: u16,
        fs_blocks: u64,
        block: u32,
    ) -> Result<Step, &'static str> {
        let count = Self::block_header(bytes, owner, depth)?;
        let entry = |i: usize| Entry::decode(&bytes[16 + i * ENTRY_SIZE..]);
        let (at, next) = pick(count, |i| entry(i).key, block, depth == 0);
        let found = at.map(entry);
        if let Some(e) = &found {
            e.check(depth, fs_blocks)?;
        }
        Ok(Step {
            entry: found,
            next: (next < count).then(|| entry(next).key),
        })
    }

    /// Checks that a node block is the node the tree says is there, and
    /// returns how many entries it holds.
    fn block_header(block: &[u8], owner: u32, depth: u16) -> Result<usize, &'static str> {
        let count = get_u16(block, 10) as usize;
        if depth > DEPTH_MAX
            || get_u16(block, 8) != depth
            || get_u32(block, 12) != owner
            || count > NODE_ENTRIES
            || count == 0
        {
            return Err("an extent node is not where the tree says");
        }
        Ok(count)
    }

    /// Decodes the root kept in an inode's body.
    pub fn decode_root(body: &[u8; INODE_BODY], fs_blocks: u64) -> Result<Self, &'static str> {
        let count = get_u16(body, 2) as usize;
        if count > ROOT_ENTRIES {
            return Err("an extent root has more entries than fit");
        }
        let node = Self {
            depth: get_u16(body, 0),
            entries: (0..count)
                .map(|i| Entry::decode(&body[8 + i * ENTRY_SIZE..]))
                .collect(),
        };
        node.validate(fs_blocks)?;
        Ok(node)
    }

    pub fn encode_root(&self) -> [u8; INODE_BODY] {
        assert!(self.entries.len() <= ROOT_ENTRIES);
        let mut body = [0u8; INODE_BODY];
        put_u16(&mut body, 0, self.depth);
        put_u16(&mut body, 2, self.entries.len() as u16);
        for (i, e) in self.entries.iter().enumerate() {
            e.encode(&mut body[8 + i * ENTRY_SIZE..]);
        }
        body
    }

    /// Decodes a node block that belongs to inode `owner` and must be at
    /// `depth`.
    pub fn decode_block(
        block: &[u8],
        owner: u32,
        depth: u16,
        fs_blocks: u64,
    ) -> Result<Self, &'static str> {
        if !sealed(block, NODE_MAGIC) {
            return Err(NODE_SUM);
        }
        Self::parse_block(block, owner, depth, fs_blocks)
    }

    /// [`Node::decode_block`] for a block whose checksum the caller has
    /// verified, or which it wrote itself and has not sealed yet.
    pub fn parse_block(
        block: &[u8],
        owner: u32,
        depth: u16,
        fs_blocks: u64,
    ) -> Result<Self, &'static str> {
        let count = Self::block_header(block, owner, depth)?;
        let node = Self {
            depth,
            entries: (0..count)
                .map(|i| Entry::decode(&block[16 + i * ENTRY_SIZE..]))
                .collect(),
        };
        node.validate(fs_blocks)?;
        Ok(node)
    }

    pub fn encode_block(&self, owner: u32, block: &mut [u8]) {
        self.write_block(owner, block);
        seal(block);
    }

    /// [`Node::encode_block`] without the checksum: the caller seals the
    /// block before it leaves memory.
    pub fn write_block(&self, owner: u32, block: &mut [u8]) {
        assert!(self.entries.len() <= NODE_ENTRIES);
        block.fill(0);
        put_u32(block, 0, NODE_MAGIC);
        put_u16(block, 8, self.depth);
        put_u16(block, 10, self.entries.len() as u16);
        put_u32(block, 12, owner);
        for (i, e) in self.entries.iter().enumerate() {
            e.encode(&mut block[16 + i * ENTRY_SIZE..]);
        }
    }
}

/// What a block whose checksum does not match is reported as.
pub const NODE_SUM: &str = "an extent node's checksum is wrong";
pub const DIR_SUM: &str = "a directory block's checksum is wrong";

/// An inode as it is on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    /// Type and permissions; 0 for a free inode.
    pub mode: u16,
    pub flags: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    /// Bytes.
    pub size: u64,
    /// Data blocks allocated to the file.
    pub blocks: u64,
    /// Nanoseconds since 1970.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub btime: u64,
    /// Changes each time the inode number is reused.
    pub generation: u32,
    /// The next inode of the list this inode is on: the free list when it
    /// is free, the orphan list when it is being removed or truncated.
    pub next: u32,
    /// For a directory, the directory that holds it.
    pub parent: u32,
    /// For a device node, its numbers.
    pub rdev: u32,
    /// Whether the inode is on the orphan list.
    pub orphan: bool,
    /// The extent root, or the target of a short symlink.
    pub body: [u8; INODE_BODY],
}

impl Inode {
    pub fn free(next: u32, generation: u32) -> Self {
        Self {
            mode: 0,
            flags: 0,
            nlink: 0,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            btime: 0,
            generation,
            next,
            parent: 0,
            rdev: 0,
            orphan: false,
            body: [0; INODE_BODY],
        }
    }

    pub fn kind(&self) -> u16 {
        self.mode & S_IFMT
    }

    pub fn is_dir(&self) -> bool {
        self.kind() == S_IFDIR
    }

    pub fn is_free(&self) -> bool {
        self.mode == 0
    }

    /// Whether the body is an extent root.
    pub fn has_extents(&self) -> bool {
        self.flags & INODE_INLINE == 0 && matches!(self.kind(), S_IFREG | S_IFDIR | S_IFLNK)
    }

    /// Encodes inode number `ino` into its 256 bytes. The number is part of
    /// the checksum, so an inode read from the wrong place is not valid.
    pub fn encode(&self, ino: u32, b: &mut [u8]) {
        self.write(b);
        Self::seal(ino, b);
    }

    /// Computes the checksum of the inode in `b`.
    pub fn seal(ino: u32, b: &mut [u8]) {
        let crc = crc32c(crc32c(0, &ino.to_le_bytes()), &b[..252]);
        put_u32(b, 252, crc);
    }

    /// [`Inode::encode`] without the checksum: the caller computes it
    /// with [`Inode::seal`] before the inode leaves memory.
    pub fn write(&self, b: &mut [u8]) {
        b[..INODE_SIZE].fill(0);
        put_u16(b, 0, self.mode);
        put_u16(b, 2, self.flags);
        put_u32(b, 4, self.nlink);
        put_u32(b, 8, self.uid);
        put_u32(b, 12, self.gid);
        put_u64(b, 16, self.size);
        put_u64(b, 24, self.blocks);
        put_u64(b, 32, self.atime);
        put_u64(b, 40, self.mtime);
        put_u64(b, 48, self.ctime);
        put_u64(b, 56, self.btime);
        put_u32(b, 64, self.generation);
        put_u32(b, 68, self.next);
        put_u32(b, 72, self.parent);
        put_u32(b, 76, self.rdev);
        b[80] = u8::from(self.orphan);
        b[96..96 + INODE_BODY].copy_from_slice(&self.body);
    }

    pub fn decode(ino: u32, b: &[u8]) -> Result<Self, &'static str> {
        if !sum_matches(u64::from(get_u32(b, 252)), || {
            u64::from(crc32c(crc32c(0, &ino.to_le_bytes()), &b[..252]))
        }) {
            return Err("an inode's checksum is wrong");
        }
        Self::parse(b)
    }

    /// [`Inode::decode`] for an inode whose checksum the caller has
    /// verified, or which it wrote itself and has not sealed yet.
    pub fn parse(b: &[u8]) -> Result<Self, &'static str> {
        let mut inode = Self {
            mode: get_u16(b, 0),
            flags: get_u16(b, 2),
            nlink: get_u32(b, 4),
            uid: get_u32(b, 8),
            gid: get_u32(b, 12),
            size: get_u64(b, 16),
            blocks: get_u64(b, 24),
            atime: get_u64(b, 32),
            mtime: get_u64(b, 40),
            ctime: get_u64(b, 48),
            btime: get_u64(b, 56),
            generation: get_u32(b, 64),
            next: get_u32(b, 68),
            parent: get_u32(b, 72),
            rdev: get_u32(b, 76),
            orphan: b[80] != 0,
            body: [0; INODE_BODY],
        };
        inode.body.copy_from_slice(&b[96..96 + INODE_BODY]);
        if inode.flags & !INODE_INLINE != 0 {
            return Err("an inode has a flag this code does not know");
        }
        if inode.flags & INODE_INLINE != 0
            && (inode.kind() != S_IFLNK || inode.size > INODE_BODY as u64)
        {
            return Err("an inode's inline body is impossible");
        }
        if inode.size > (FILE_BLOCKS_MAX + 1) * BLOCK as u64 {
            return Err("an inode is larger than the largest file");
        }
        Ok(inode)
    }
}

/// The root block: what changes about the file system as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// Inodes the inode file has room for.
    pub inodes: u32,
    /// Inodes in use.
    pub live_inodes: u32,
    /// Head of the list of free inodes, 0 when empty.
    pub free_head: u32,
    /// Head of the list of inodes to finish removing or truncating.
    pub orphan_head: u32,
    pub next_generation: u32,
    /// The inode of the inode file.
    pub inode_file: Inode,
}

impl Root {
    pub fn encode(&self, block: &mut [u8]) {
        self.write(block);
        seal(block);
    }

    /// [`Root::encode`] without the checksum.
    pub fn write(&self, block: &mut [u8]) {
        block.fill(0);
        put_u32(block, 0, ROOT_MAGIC);
        put_u32(block, 8, self.inodes);
        put_u32(block, 12, self.live_inodes);
        put_u32(block, 16, self.free_head);
        put_u32(block, 20, self.orphan_head);
        put_u32(block, 24, self.next_generation);
        self.inode_file
            .encode(INODE_FILE, &mut block[INODE_SIZE..2 * INODE_SIZE]);
    }

    pub fn decode(block: &[u8]) -> Result<Self, &'static str> {
        if !sealed(block, ROOT_MAGIC) {
            return Err("the root block's checksum is wrong");
        }
        let root = Self {
            inodes: get_u32(block, 8),
            live_inodes: get_u32(block, 12),
            free_head: get_u32(block, 16),
            orphan_head: get_u32(block, 20),
            next_generation: get_u32(block, 24),
            inode_file: Inode::decode(INODE_FILE, &block[INODE_SIZE..2 * INODE_SIZE])?,
        };
        if !root.inodes.is_multiple_of(INODES_PER_BLOCK)
            || root.live_inodes > root.inodes
            || root.free_head >= root.inodes.max(1)
            || root.orphan_head >= root.inodes.max(1)
            || root.inode_file.size != u64::from(root.inodes) * INODE_SIZE as u64
        {
            return Err("the root block contradicts itself");
        }
        Ok(root)
    }
}

/// Bytes a directory entry with a name of `name_len` bytes occupies.
pub const fn dirent_size(name_len: usize) -> usize {
    (8 + name_len + 7) & !7
}

/// First byte of the entries in a directory block.
pub const DIR_HEADER: usize = 8;

/// One record of a directory block. A record with inode 0 is free space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirRecord<'a> {
    /// Offset of the record in its block.
    pub offset: usize,
    /// Bytes to the next record.
    pub size: usize,
    pub ino: u32,
    /// The file type bits of the inode's mode, shifted down by 12.
    pub kind: u8,
    pub name: &'a [u8],
}

/// Walks the records of a directory block, checking each before yielding
/// it. A block that does not parse to its last byte is an error.
pub fn dir_records(block: &[u8]) -> Result<Vec<DirRecord<'_>>, &'static str> {
    if !sealed(block, DIR_MAGIC) {
        return Err(DIR_SUM);
    }
    dir_records_parsed(block)
}

/// [`dir_records`] for a block whose checksum the caller has verified, or
/// which it changed itself and has not sealed yet.
pub fn dir_records_parsed(block: &[u8]) -> Result<Vec<DirRecord<'_>>, &'static str> {
    if get_u32(block, 0) != DIR_MAGIC {
        return Err("a directory block is not one");
    }
    let mut records = Vec::new();
    let mut at = DIR_HEADER;
    while at < BLOCK {
        let ino = get_u32(block, at);
        let size = get_u16(block, at + 4) as usize;
        let name_len = block[at + 6] as usize;
        if size < 8 || !size.is_multiple_of(8) || at + size > BLOCK || dirent_size(name_len) > size
        {
            return Err("a directory record has an impossible size");
        }
        let name = &block[at + 8..at + 8 + name_len];
        if ino != 0
            && (name.is_empty()
                || name.contains(&b'/')
                || name.contains(&0)
                || name == b"."
                || name == b"..")
        {
            return Err("a directory entry has an impossible name");
        }
        records.push(DirRecord {
            offset: at,
            size,
            ino,
            kind: block[at + 7],
            name,
        });
        at += size;
    }
    Ok(records)
}

/// The size and the inode of the record at `at` in a directory block,
/// checking only what keeps a walk inside the block: for changes to a
/// block whose records were checked when it was read.
pub fn dir_span(block: &[u8], at: usize) -> Result<(usize, u32), &'static str> {
    if at + 8 > BLOCK {
        return Err("a directory record has an impossible size");
    }
    let size = get_u16(block, at + 4) as usize;
    if size < 8 || !size.is_multiple_of(8) || at + size > BLOCK {
        return Err("a directory record has an impossible size");
    }
    Ok((size, get_u32(block, at)))
}

/// Sets the size of the record at `offset`.
pub fn put_dir_size(block: &mut [u8], offset: usize, size: usize) {
    put_u16(block, offset + 4, size as u16);
}

/// Writes a record's header and name. The caller has made room.
pub fn put_dir_record(
    block: &mut [u8],
    offset: usize,
    size: usize,
    ino: u32,
    kind: u8,
    name: &[u8],
) {
    block[offset..offset + size].fill(0);
    put_u32(block, offset, ino);
    put_u16(block, offset + 4, size as u16);
    block[offset + 6] = name.len() as u8;
    block[offset + 7] = kind;
    block[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
}

/// An empty directory block: one free record.
pub fn empty_dir_block(block: &mut [u8]) {
    empty_dir_block_unsealed(block);
    seal(block);
}

/// [`empty_dir_block`] without the checksum.
pub fn empty_dir_block_unsealed(block: &mut [u8]) {
    block.fill(0);
    put_u32(block, 0, DIR_MAGIC);
    put_dir_record(block, DIR_HEADER, BLOCK - DIR_HEADER, 0, 0, b"");
}

/// The journal's header, in the first sector of the journal's first block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalHeader {
    /// Sequence number of the first transaction to replay.
    pub tail_seq: u64,
    /// Where it starts, as a block index inside the journal (1 or more).
    pub tail_block: u64,
}

impl JournalHeader {
    pub fn encode(&self) -> [u8; 512] {
        let mut b = [0u8; 512];
        put_u32(&mut b, 0, JOURNAL_MAGIC);
        put_u64(&mut b, 8, self.tail_seq);
        put_u64(&mut b, 16, self.tail_block);
        let crc = crc32c(0, &b[..508]);
        put_u32(&mut b, 508, crc);
        b
    }

    pub fn decode(b: &[u8], journal_blocks: u64) -> Result<Self, &'static str> {
        if get_u32(b, 0) != JOURNAL_MAGIC
            || !sum_matches(u64::from(get_u32(b, 508)), || {
                u64::from(crc32c(0, &b[..508]))
            })
        {
            return Err("the journal's header is damaged");
        }
        let header = Self {
            tail_seq: get_u64(b, 8),
            tail_block: get_u64(b, 16),
        };
        if header.tail_block == 0 || header.tail_block >= journal_blocks {
            return Err("the journal's header points outside the journal");
        }
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_matches_the_standard_check_value() {
        assert_eq!(crc32c(0, b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(crc32c(0, b"1234"), b"56789"), 0xe306_9283);
        // Thirty-two bytes of zeros and of ones, from RFC 3720, and every
        // split of a longer message against the whole.
        assert_eq!(crc32c(0, &[0u8; 32]), 0x8a91_36aa);
        assert_eq!(crc32c(0, &[0xffu8; 32]), 0x62a8_ab43);
        let message: [u8; 61] = core::array::from_fn(|i| (i * 37 + 11) as u8);
        let whole = crc32c(0, &message);
        for cut in 0..message.len() {
            assert_eq!(crc32c(crc32c(0, &message[..cut]), &message[cut..]), whole);
        }
    }

    #[test]
    fn siphash_matches_the_reference_vectors() {
        // From the reference implementation: key 00..0f, messages 00..n.
        let key: [u8; 16] = core::array::from_fn(|i| i as u8);
        let message: [u8; 64] = core::array::from_fn(|i| i as u8);
        for (len, expected) in [
            (0usize, 0x726f_db47_dd0e_0e31u64),
            (1, 0x74f8_39c5_93dc_67fd),
            (7, 0xab02_00f5_8b01_d137),
            (8, 0x93f5_f579_9a93_2462),
            (15, 0xa129_ca61_49be_45e5),
            (63, 0x958a_324c_eb06_4572),
        ] {
            let mut whole = SipHash::new(&key);
            whole.write(&message[..len]);
            assert_eq!(whole.finish(), expected, "{len} bytes");
            // The same bytes in uneven pieces.
            let mut pieces = SipHash::new(&key);
            for piece in message[..len].chunks(3) {
                pieces.write(piece);
            }
            assert_eq!(pieces.finish(), expected, "{len} bytes in pieces");
        }
    }

    #[test]
    fn a_crc_over_inodes_is_blind_to_them_and_the_journal_hash_is_not() {
        // Two blocks of valid inodes that say different things.
        let block = |size: u64| {
            let mut raw = [0u8; BLOCK];
            for ino in 0..INODES_PER_BLOCK {
                let mut inode = Inode::free(0, 1);
                inode.mode = S_IFREG;
                inode.size = size + u64::from(ino);
                let at = ino as usize * INODE_SIZE;
                inode.encode(ino, &mut raw[at..at + INODE_SIZE]);
            }
            raw
        };
        let (a, b) = (block(1), block(1000));
        assert_ne!(a, b);
        assert_eq!(
            crc32c(7, &a),
            crc32c(7, &b),
            "the property that rules CRC-32C out"
        );
        let hash = |data: &[u8]| {
            let mut h = SipHash::new(&[9; 16]);
            h.write(data);
            h.finish()
        };
        assert_ne!(hash(&a), hash(&b));
    }

    #[test]
    fn an_inode_read_from_the_wrong_place_is_rejected() {
        let mut inode = Inode::free(0, 7);
        inode.mode = S_IFREG | 0o644;
        inode.size = 12345;
        let mut raw = [0u8; INODE_SIZE];
        inode.encode(9, &mut raw);
        assert_eq!(Inode::decode(9, &raw), Ok(inode));
        assert!(Inode::decode(10, &raw).is_err());
        raw[17] ^= 1;
        assert!(Inode::decode(9, &raw).is_err());
    }

    #[test]
    fn a_superblock_with_an_impossible_layout_is_rejected() {
        let sb = Superblock {
            blocks: 4096,
            bitmap_blocks: 1,
            journal_start: 4,
            journal_blocks: 64,
            uuid: [3; 16],
            label: [0; 32],
            created_ns: 1,
            incompat: 0,
            ro_compat: 0,
        };
        let raw = sb.encode();
        assert_eq!(Superblock::decode(&raw, 4096), Ok(sb.clone()));
        assert!(
            Superblock::decode(&raw, 4095).is_err(),
            "larger than the device"
        );
        for change in [
            |s: &mut Superblock| s.journal_blocks = u64::MAX,
            |s: &mut Superblock| s.journal_blocks = 1,
            |s: &mut Superblock| s.journal_start = 3,
            |s: &mut Superblock| s.bitmap_blocks = 0,
            |s: &mut Superblock| s.incompat = 1,
        ] {
            let mut bad = sb.clone();
            change(&mut bad);
            assert!(Superblock::decode(&bad.encode(), 4096).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_directory_block_that_does_not_parse_is_rejected() {
        let mut block = [0u8; BLOCK];
        empty_dir_block(&mut block);
        assert_eq!(dir_records(&block).unwrap().len(), 1);
        put_dir_record(&mut block, DIR_HEADER, 16, 5, 8, b"a");
        put_dir_record(
            &mut block,
            DIR_HEADER + 16,
            BLOCK - DIR_HEADER - 16,
            0,
            0,
            b"",
        );
        seal(&mut block);
        let records = dir_records(&block).unwrap();
        assert_eq!((records[0].ino, records[0].name), (5, &b"a"[..]));
        for (at, value) in [
            (DIR_HEADER + 4, 7u8),
            (DIR_HEADER + 4, 0),
            (DIR_HEADER + 6, 200),
            (DIR_HEADER + 8, b'/'),
        ] {
            let mut bad = block;
            bad[at] = value;
            seal(&mut bad);
            assert!(dir_records(&bad).is_err(), "byte {at} = {value}");
        }
        block[100] ^= 1;
        assert!(
            dir_records(&block).is_err(),
            "a flipped bit fails the checksum"
        );
    }

    #[test]
    fn an_extent_node_with_overlaps_or_wild_pointers_is_rejected() {
        let good = Node {
            depth: 0,
            entries: alloc::vec![
                Entry {
                    key: 0,
                    len: 4,
                    ptr: 100
                },
                Entry {
                    key: 4,
                    len: 1,
                    ptr: 200
                }
            ],
        };
        assert_eq!(
            Node::decode_root(&good.encode_root(), 1000),
            Ok(good.clone())
        );
        let mut block = [0u8; BLOCK];
        good.encode_block(7, &mut block);
        assert_eq!(Node::decode_block(&block, 7, 0, 1000), Ok(good.clone()));
        assert!(
            Node::decode_block(&block, 8, 0, 1000).is_err(),
            "another inode's node"
        );
        assert!(
            Node::decode_block(&block, 7, 1, 1000).is_err(),
            "the wrong depth"
        );
        for entries in [
            alloc::vec![
                Entry {
                    key: 0,
                    len: 4,
                    ptr: 100
                },
                Entry {
                    key: 3,
                    len: 1,
                    ptr: 200
                }
            ],
            alloc::vec![Entry {
                key: 0,
                len: 0,
                ptr: 100
            }],
            alloc::vec![Entry {
                key: 0,
                len: 4,
                ptr: 999
            }],
            alloc::vec![Entry {
                key: 0,
                len: 4,
                ptr: u64::MAX
            }],
            alloc::vec![Entry {
                key: u32::MAX,
                len: 2,
                ptr: 10
            }],
        ] {
            let bad = Node { depth: 0, entries };
            assert!(
                Node::decode_root(&bad.encode_root(), 1000).is_err(),
                "{bad:?}"
            );
        }
        let deep = Node {
            depth: DEPTH_MAX + 1,
            entries: alloc::vec![],
        };
        assert!(Node::decode_root(&deep.encode_root(), 1000).is_err());
    }
}

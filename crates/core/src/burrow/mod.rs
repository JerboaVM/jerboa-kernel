//! Burrow: the file system of Jerboa images and volumes.
//!
//! A journaling file system with extents, written for one application per
//! virtual machine on a virtio disk:
//!
//! - file data is written in place and found through a tree of extents per
//!   file, so a random overwrite costs one write and no metadata;
//! - metadata changes are grouped in transactions and go through a journal,
//!   so after a crash the file system is at a transaction boundary;
//! - a transaction is written only after the data it refers to has been
//!   flushed, so a file never shows blocks the application did not write;
//! - what `sync` promised is on the disk when it returns.
//!
//! The format is in [`format`] and `docs/BURROW.md`. The code here is the
//! metadata engine: it runs under one lock, on the host and in the kernel,
//! and does device I/O only to read metadata it does not have cached, to
//! commit and to checkpoint. The kernel moves file data itself, through
//! its page cache, using [`Fs::mapping`], [`Fs::reserve`] and [`Fs::map`];
//! [`Fs::read`] and [`Fs::write`] do the same without a cache for the host
//! tools and the tests.

pub mod check;
pub mod format;
pub mod journal;
mod ops;
mod promise;
pub mod space;
mod tree;

#[cfg(test)]
mod tests;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::block::{BlockDevice, IoError};
use format::*;
use journal::{
    CommitPlan, DataRun, journal_cost, read_block, ring_next, write_header, write_sorted,
};
use space::Allocator;

pub use format::{BLOCK, Inode, NAME_MAX, ROOT_INODE};
pub use ops::{DirEntry, FILE_MAX, Run, SetAttr, Unlinked};
pub use tree::Mapping;

/// Why an operation on the file system failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    NoSpace,
    NameTooLong,
    Invalid,
    TooLarge,
    TooManyLinks,
    /// The file system is mounted read-only, or stopped accepting changes
    /// after an error.
    ReadOnly,
    /// A commit is being written; the caller waits for it and tries again.
    Busy,
    Io(IoError),
    /// What is on the disk contradicts the format.
    Corrupt(&'static str),
}

impl From<IoError> for FsError {
    fn from(e: IoError) -> Self {
        Self::Io(e)
    }
}

/// Options for [`Fs::format`].
#[derive(Debug, Clone)]
pub struct FormatOptions {
    pub label: [u8; 32],
    pub uuid: [u8; 16],
    /// Creation time, also the root directory's.
    pub now_ns: u64,
    /// Journal size in blocks; `None` picks one for the device's size.
    pub journal_blocks: Option<u64>,
    /// Owner and permissions of the root directory.
    pub root_mode: u16,
    pub root_uid: u32,
    pub root_gid: u32,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            label: [0; 32],
            uuid: [0; 16],
            now_ns: 0,
            journal_blocks: None,
            root_mode: 0o755,
            root_uid: 0,
            root_gid: 0,
        }
    }
}

/// Space and inode counts, for `statfs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub blocks: u64,
    pub free_blocks: u64,
    pub inodes: u64,
    pub free_inodes: u64,
}

struct Buf {
    data: Vec<u8>,
    /// When the buffer was last used, by the cache's clock.
    used: u64,
    /// For a block that carries a checksum of its own.
    sum: Sum,
    /// For a block of the inode file, whose inodes each carry a checksum:
    /// one bit per inode, set once its checksum has been verified.
    inodes_good: u16,
    /// The inodes written since, whose checksums are computed at commit.
    inodes_stale: u16,
    /// The number of the block's first inode, which those checksums
    /// cover. Set with `inodes_stale`.
    inodes_first: u32,
}

/// What is known of the checksum in a buffer. A checksum of a whole block
/// costs more than the lookup or the change that touches the block, so it
/// is verified once, when the block comes from the disk, and computed
/// once, when the block goes to the journal.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sum {
    /// As read from the disk: not verified yet.
    Unread,
    /// The checksum matches the contents.
    Good,
    /// The contents changed since: the checksum is computed at commit.
    Stale,
}

/// An extent freed by the running transaction.
struct Freed {
    start: u64,
    len: u64,
    meta: bool,
}

/// A mounted file system.
/// Bytes a file grew by, for the running transaction to carry.
struct Tail {
    ino: u32,
    run: DataRun,
}

pub struct Fs {
    dev: Arc<dyn BlockDevice>,
    sb: Superblock,
    root: Root,
    read_only: bool,
    /// Set by an I/O error or by corruption found while changing
    /// something: from then on nothing is written.
    failed: bool,

    cache: BTreeMap<u64, Buf>,
    /// Where each block of the inode file is, by its position in the
    /// file; 0 is not known yet. The inode file only grows and its blocks
    /// never move, so an entry stays true. Every read of an inode would
    /// otherwise walk the file's extent tree.
    inode_map: Vec<u64>,
    /// The root changed in the running transaction and its block does
    /// not say so yet: it is written once, when the transaction closes.
    root_stale: bool,
    clock: u64,
    cache_limit: usize,
    /// Blocks changed by the running transaction.
    txn: BTreeSet<u64>,
    /// What each of them held when it joined the transaction, which is
    /// what the transaction before left: a small transaction is written
    /// as its difference from this. `None` for a block whose old contents
    /// are not known, such as one just allocated.
    base: BTreeMap<u64, Option<Arc<[u8]>>>,
    /// Whether the running transaction maps data written since the last
    /// flush.
    txn_data: bool,
    /// Bytes the running transaction makes part of a file by growing it,
    /// which it will carry itself instead of asking for that flush.
    tails: Vec<Tail>,
    /// What the last transaction written carries of that kind. A crash
    /// puts these bytes back, so they are not written over in place
    /// while this is the last transaction: see [`Fs::before_write`].
    tail_last: Vec<DataRun>,
    txn_freed: Vec<Freed>,
    /// Files the running transaction shrank to a size inside a block, and
    /// those of the transaction being committed (see `Fs::settle`).
    cut: BTreeSet<u32>,
    cut_committing: BTreeSet<u32>,
    /// Runs of blocks handed out by `place` and not mapped or given back
    /// yet. Each keeps one free block from everyone else: the leaf its
    /// extent may have to split when it is mapped.
    /// The blocks promised to files count too (`promised`).
    held: u64,
    promised: promise::Promises,
    /// Committed blocks not yet written in place, with their contents as
    /// committed. Reads go here before the disk.
    pinned: BTreeMap<u64, Arc<[u8]>>,
    /// On a read-only device, blocks of data as the journal's last
    /// transaction leaves them: whoever reads a file's data looks here
    /// first ([`Fs::patched`]). Empty on a device that can be written,
    /// where mounting writes them in place.
    patched: BTreeMap<u64, Arc<[u8]>>,
    /// A commit plan is out.
    committing: bool,

    next_seq: u64,
    /// Ring position of the oldest transaction not checkpointed.
    tail: u64,
    tail_seq: u64,
    /// Ring position the next transaction is written at.
    head: u64,
    /// Sectors of the block at `head` that hold one-sector transactions.
    /// The next of those goes after them; anything else starts at the
    /// next block.
    head_minis: u8,

    alloc: Allocator,
    /// Blocks freed by committed transactions that stay busy until the
    /// journal no longer holds a copy of them.
    limbo: Vec<(u64, u64)>,
    dirs: BTreeMap<u32, ops::DirIndex>,
}

/// Metadata buffers kept in memory before clean ones are dropped: 32 MiB.
const CACHE_LIMIT: usize = 8192;

/// Blocks the allocator must have free before an operation that may grow
/// an extent tree, a directory and the inode file starts: with them in
/// hand the operation cannot run out half way.
pub(crate) const HEADROOM: u64 = 3 * (DEPTH_MAX as u64 + 2);

impl Fs {
    /// Creates an empty file system on `dev` and flushes it.
    pub fn format(dev: &dyn BlockDevice, options: &FormatOptions) -> Result<(), FsError> {
        let blocks = dev.sectors() / BLOCK_SECTORS;
        let bitmap_blocks = blocks.div_ceil(BITS_PER_BLOCK);
        let journal_blocks = options
            .journal_blocks
            .unwrap_or_else(|| journal_blocks_for(blocks));
        let sb = Superblock {
            blocks,
            bitmap_blocks,
            journal_start: BITMAP_START + bitmap_blocks,
            journal_blocks,
            uuid: options.uuid,
            label: options.label,
            created_ns: options.now_ns,
            incompat: 0,
            ro_compat: 0,
        };
        // Room for the fixed regions, the first inode block and a little
        // to store.
        if journal_blocks < JOURNAL_MIN || blocks < sb.data_start() + 16 {
            return Err(FsError::NoSpace);
        }
        let inode_block = sb.data_start();

        // The journal header first: until the superblock is written
        // nothing reads it.
        write_header(
            dev,
            &sb,
            JournalHeader {
                tail_seq: 1,
                tail_block: 1,
            },
        )?;
        // A stale descriptor at the tail could not be mistaken for
        // transaction 1 of this file system only by luck: clear it.
        journal::write_blocks(dev, sb.journal_start + 1, &vec![0u8; BLOCK])?;

        let mut block = vec![0u8; BLOCK];
        for i in 0..bitmap_blocks {
            block.fill(0);
            let first = i * BITS_PER_BLOCK;
            for bit in 0..BITS_PER_BLOCK {
                let b = first + bit;
                // In use: the fixed regions, the first inode block, and
                // the bits past the end of the device.
                if b <= inode_block || b >= blocks {
                    block[(bit / 8) as usize] |= 1 << (bit % 8);
                }
            }
            journal::write_blocks(dev, BITMAP_START + i, &block)?;
        }

        // The first block of the inode file: 0 and 1 are never used, 2 is
        // the root directory, the rest are free and chained.
        block.fill(0);
        for ino in 0..INODES_PER_BLOCK {
            let at = ino as usize * INODE_SIZE;
            let inode = match ino {
                0 | INODE_FILE => Inode::free(0, 0),
                ROOT_INODE => {
                    let mut root = Inode::free(0, 1);
                    root.mode = S_IFDIR | (options.root_mode & 0o7777);
                    root.nlink = 2;
                    root.uid = options.root_uid;
                    root.gid = options.root_gid;
                    root.parent = ROOT_INODE;
                    root.atime = options.now_ns;
                    root.mtime = options.now_ns;
                    root.ctime = options.now_ns;
                    root.btime = options.now_ns;
                    root.body = Node::empty().encode_root();
                    root
                }
                _ => Inode::free(
                    if ino + 1 < INODES_PER_BLOCK {
                        ino + 1
                    } else {
                        0
                    },
                    0,
                ),
            };
            inode.encode(ino, &mut block[at..at + INODE_SIZE]);
        }
        journal::write_blocks(dev, inode_block, &block)?;

        let mut inode_file = Inode::free(0, 1);
        inode_file.mode = S_IFREG;
        inode_file.nlink = 1;
        inode_file.size = u64::from(INODES_PER_BLOCK) * INODE_SIZE as u64;
        inode_file.blocks = 1;
        inode_file.body = Node {
            depth: 0,
            entries: vec![Entry {
                key: 0,
                len: 1,
                ptr: inode_block,
            }],
        }
        .encode_root();
        let root = Root {
            inodes: INODES_PER_BLOCK,
            live_inodes: 1,
            free_head: ROOT_INODE + 1,
            orphan_head: 0,
            next_generation: 2,
            inode_file,
        };
        root.encode(&mut block);
        journal::write_blocks(dev, ROOT_BLOCK, &block)?;
        dev.flush()?;

        // The superblock last, so a format that was interrupted leaves a
        // device that does not mount rather than half a file system.
        block.fill(0);
        block[..512].copy_from_slice(&sb.encode());
        for copy in SUPER_BLOCKS {
            journal::write_blocks(dev, copy, &block)?;
        }
        dev.flush()?;
        Ok(())
    }

    /// Whether `dev` starts with a Burrow superblock, without mounting it.
    pub fn probe(dev: &dyn BlockDevice) -> bool {
        Self::read_super(dev).is_ok()
    }

    /// The label of the file system on `dev`, without mounting it.
    pub fn label(dev: &dyn BlockDevice) -> Option<[u8; 32]> {
        Self::read_super(dev).ok().map(|sb| sb.label)
    }

    fn read_super(dev: &dyn BlockDevice) -> Result<Superblock, FsError> {
        let device_blocks = dev.sectors() / BLOCK_SECTORS;
        let mut sector = [0u8; 512];
        let mut last = FsError::Corrupt("not a Burrow file system");
        for copy in SUPER_BLOCKS {
            if copy >= device_blocks {
                continue;
            }
            match dev.read(copy * BLOCK_SECTORS, &mut sector) {
                Ok(()) => match Superblock::decode(&sector, device_blocks) {
                    Ok(sb) => return Ok(sb),
                    Err(why) => last = FsError::Corrupt(why),
                },
                Err(e) => last = e.into(),
            }
        }
        Err(last)
    }

    /// Mounts the file system on `dev`: replays the journal, and finishes
    /// the removals and truncations a crash interrupted. On a read-only
    /// device the journal is replayed in memory and nothing is written.
    pub fn mount(dev: Arc<dyn BlockDevice>) -> Result<Self, FsError> {
        let sb = Self::read_super(&*dev)?;
        let read_only = dev.read_only() || sb.ro_compat != 0;
        let replayed = journal::replay(&*dev, &sb)?;
        let mut pinned = replayed.blocks;
        let (mut tail, mut tail_seq) = (replayed.head, replayed.next_seq);
        // Data the last transaction carries goes over what is in place.
        let mut patched: BTreeMap<u64, Arc<[u8]>> = BTreeMap::new();
        for run in &replayed.data {
            let mut data = vec![0u8; BLOCK];
            match patched.get(&run.block) {
                Some(known) => data.copy_from_slice(known),
                None => read_block(&*dev, run.block, &mut data)?,
            }
            data[run.at..run.at + run.bytes.len()].copy_from_slice(&run.bytes);
            patched.insert(run.block, data.into());
        }
        if read_only {
            // The journal stays as it is; its blocks are served from
            // memory.
            let mut sector = [0u8; 512];
            dev.read(sb.journal_start * BLOCK_SECTORS, &mut sector)?;
            let header =
                JournalHeader::decode(&sector, sb.journal_blocks).map_err(FsError::Corrupt)?;
            (tail, tail_seq) = (header.tail_block, header.tail_seq);
        } else if replayed.transactions > 0 {
            let blocks: Vec<(u64, Arc<[u8]>)> = pinned
                .iter()
                .chain(patched.iter())
                .map(|(b, d)| (*b, d.clone()))
                .collect();
            write_sorted(&*dev, &blocks)?;
            dev.flush()?;
            write_header(
                &*dev,
                &sb,
                JournalHeader {
                    tail_seq,
                    tail_block: tail,
                },
            )?;
            dev.flush()?;
            pinned.clear();
            patched.clear();
        }

        let mut block = vec![0u8; BLOCK];
        match pinned.get(&ROOT_BLOCK) {
            Some(data) => block.copy_from_slice(data),
            None => read_block(&*dev, ROOT_BLOCK, &mut block)?,
        }
        let root = Root::decode(&block).map_err(FsError::Corrupt)?;

        let mut fs = Self {
            alloc: Allocator::new(sb.blocks),
            dev,
            sb,
            root,
            read_only,
            failed: false,
            cache: BTreeMap::new(),
            inode_map: Vec::new(),
            root_stale: false,
            clock: 0,
            cache_limit: CACHE_LIMIT,
            txn: BTreeSet::new(),
            base: BTreeMap::new(),
            txn_data: false,
            tails: Vec::new(),
            tail_last: Vec::new(),
            txn_freed: Vec::new(),
            cut: BTreeSet::new(),
            cut_committing: BTreeSet::new(),
            held: 0,
            promised: promise::Promises::default(),
            pinned,
            patched,
            committing: false,
            next_seq: replayed.next_seq,
            tail,
            tail_seq,
            head: replayed.head,
            head_minis: 0,
            limbo: Vec::new(),
            dirs: BTreeMap::new(),
        };
        fs.load_bitmap()?;
        if !fs.read_only {
            fs.finish_orphans()?;
        }
        Ok(fs)
    }

    /// Builds the allocator from the bitmap on disk.
    fn load_bitmap(&mut self) -> Result<(), FsError> {
        for i in 0..self.sb.bitmap_blocks {
            let first = i * BITS_PER_BLOCK;
            let data = self.data(BITMAP_START + i)?.to_vec();
            let mut run: Option<u64> = None;
            for bit in 0..BITS_PER_BLOCK.min(self.sb.blocks - first) {
                let used = data[(bit / 8) as usize] >> (bit % 8) & 1 == 1;
                match (used, run) {
                    (false, None) => run = Some(first + bit),
                    (true, Some(start)) => {
                        self.alloc.release(start, first + bit - start);
                        run = None;
                    }
                    _ => {}
                }
            }
            if let Some(start) = run {
                self.alloc.release(
                    start,
                    first + BITS_PER_BLOCK.min(self.sb.blocks - first) - start,
                );
            }
        }
        // Whatever the bitmap says, the fixed regions are never handed out.
        for block in 0..self.sb.data_start() {
            if !self.alloc.is_busy(block) {
                return Err(FsError::Corrupt("the bitmap marks a fixed region as free"));
            }
        }
        Ok(())
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only || self.failed
    }

    pub fn stats(&self) -> Stats {
        let waiting: u64 = self
            .limbo
            .iter()
            .map(|(_, len)| *len)
            .chain(self.txn_freed.iter().map(|f| f.len))
            .sum();
        Stats {
            blocks: self.sb.blocks - self.sb.data_start(),
            free_blocks: self.alloc.free() + waiting,
            // The slots made, less the two numbers no inode has, and one
            // more for each free block, which can become a block of
            // inodes. The free ones are the same less those in use, so
            // that the two always differ by the inodes in use: the total
            // was once the larger of two other things, and smaller than
            // the free ones on a file system with few files.
            inodes: u64::from(self.root.inodes.saturating_sub(2)) + self.alloc.free(),
            free_inodes: u64::from(
                self.root
                    .inodes
                    .saturating_sub(2)
                    .saturating_sub(self.root.live_inodes),
            ) + self.alloc.free(),
        }
    }

    // ----- The buffer cache and the running transaction -----

    fn check_block(&self, block: u64) -> Result<(), FsError> {
        if block < ROOT_BLOCK
            || block >= self.sb.blocks
            || (self.sb.journal_start..self.sb.data_start()).contains(&block)
        {
            return Err(FsError::Corrupt(
                "a pointer leads to a block that holds no metadata",
            ));
        }
        Ok(())
    }

    fn load(&mut self, block: u64) -> Result<&mut Buf, FsError> {
        self.check_block(block)?;
        self.clock += 1;
        if !self.cache.contains_key(&block) {
            let mut data = vec![0u8; BLOCK];
            match self.pinned.get(&block) {
                Some(committed) => data.copy_from_slice(committed),
                None => read_block(&*self.dev, block, &mut data)?,
            }
            self.shrink_cache();
            self.cache.insert(
                block,
                Buf {
                    data,
                    used: 0,
                    sum: Sum::Unread,
                    inodes_good: 0,
                    inodes_stale: 0,
                    inodes_first: 0,
                },
            );
        }
        let buf = self
            .cache
            .get_mut(&block)
            .expect("the buffer was just inserted");
        buf.used = self.clock;
        Ok(buf)
    }

    /// Drops the clean buffers used longest ago once the cache is over its
    /// limit. A buffer in the running transaction is never dropped: it is
    /// the only copy of its contents.
    fn shrink_cache(&mut self) {
        if self.cache.len() < self.cache_limit {
            return;
        }
        let mut clean: Vec<(u64, u64)> = self
            .cache
            .iter()
            .filter(|(b, _)| !self.txn.contains(b))
            .map(|(b, buf)| (buf.used, *b))
            .collect();
        clean.sort_unstable();
        for (_, block) in clean.iter().take(clean.len() / 2) {
            self.cache.remove(block);
        }
    }

    /// Releases memory: clean buffers and directory indexes. The kernel
    /// calls this when it runs short.
    pub fn shrink(&mut self) {
        let txn = &self.txn;
        self.cache.retain(|block, _| txn.contains(block));
        self.dirs.clear();
    }

    /// Sets how many metadata buffers are kept before clean ones go.
    pub fn set_cache_limit(&mut self, buffers: usize) {
        self.cache_limit = buffers.max(16);
    }

    /// The contents of a metadata block.
    fn data(&mut self, block: u64) -> Result<&[u8], FsError> {
        Ok(&self.load(block)?.data)
    }

    fn writable(&self) -> Result<(), FsError> {
        if self.read_only || self.failed {
            Err(FsError::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// The contents of a metadata block, to change: the block joins the
    /// running transaction.
    fn modify(&mut self, block: u64) -> Result<&mut [u8], FsError> {
        self.writable()?;
        self.load(block)?;
        if self.txn.insert(block) && !self.base.contains_key(&block) {
            // Outside a transaction a buffer holds what was committed.
            let committed = match self.pinned.get(&block) {
                Some(committed) => committed.clone(),
                None => Arc::from(&self.cache[&block].data[..]),
            };
            self.base.insert(block, Some(committed));
        }
        Ok(&mut self
            .cache
            .get_mut(&block)
            .expect("the buffer was just loaded")
            .data)
    }

    /// A metadata block whose old contents do not matter: zeroed, in the
    /// running transaction, without reading the disk.
    fn fresh(&mut self, block: u64) -> Result<&mut [u8], FsError> {
        self.writable()?;
        self.check_block(block)?;
        self.clock += 1;
        self.txn.insert(block);
        self.base.insert(block, None);
        let buf = self.cache.entry(block).or_insert_with(|| Buf {
            data: vec![0u8; BLOCK],
            used: 0,
            sum: Sum::Good,
            inodes_good: 0,
            inodes_stale: 0,
            inodes_first: 0,
        });
        buf.used = self.clock;
        buf.sum = Sum::Good;
        buf.inodes_good = 0;
        buf.inodes_stale = 0;
        buf.data.fill(0);
        Ok(&mut buf.data)
    }

    /// The contents of a metadata block that carries a checksum, which is
    /// verified the first time the block is used after it was read.
    fn sealed_data(
        &mut self,
        block: u64,
        magic: u32,
        wrong: &'static str,
    ) -> Result<&[u8], FsError> {
        let buf = self.load(block)?;
        if buf.sum == Sum::Unread {
            if !sealed(&buf.data, magic) {
                return Err(FsError::Corrupt(wrong));
            }
            buf.sum = Sum::Good;
        }
        Ok(&buf.data)
    }

    /// [`Fs::modify`] for a block that carries a checksum: what was read
    /// is verified first, and the checksum of what the caller leaves is
    /// computed when the transaction is committed.
    fn sealed_modify(
        &mut self,
        block: u64,
        magic: u32,
        wrong: &'static str,
    ) -> Result<&mut [u8], FsError> {
        self.sealed_data(block, magic, wrong)?;
        self.rewrite(block)
    }

    /// [`Fs::modify`] for a block with a checksum that the caller writes
    /// whole: nothing of what it held matters.
    fn rewrite(&mut self, block: u64) -> Result<&mut [u8], FsError> {
        self.modify(block)?;
        let buf = self
            .cache
            .get_mut(&block)
            .expect("the buffer was just loaded");
        buf.sum = Sum::Stale;
        Ok(&mut buf.data)
    }

    /// Reads inode `ino` from `block` of the inode file. Its checksum is
    /// verified the first time after the block was read.
    fn inode_at(&mut self, block: u64, ino: u32) -> Result<Inode, FsError> {
        let slot = ino % INODES_PER_BLOCK;
        let at = slot as usize * INODE_SIZE;
        let buf = self.load(block)?;
        let bytes = &buf.data[at..at + INODE_SIZE];
        if (buf.inodes_good | buf.inodes_stale) & (1 << slot) != 0 {
            return Inode::parse(bytes).map_err(FsError::Corrupt);
        }
        let inode = Inode::decode(ino, bytes).map_err(FsError::Corrupt)?;
        buf.inodes_good |= 1 << slot;
        Ok(inode)
    }

    /// Writes inode `ino` in `block` of the inode file. Its checksum is
    /// computed when the transaction is committed: an operation writes
    /// the same inode several times.
    fn put_inode_at(&mut self, block: u64, ino: u32, inode: &Inode) -> Result<(), FsError> {
        let slot = ino % INODES_PER_BLOCK;
        let at = slot as usize * INODE_SIZE;
        self.modify(block)?;
        let buf = self
            .cache
            .get_mut(&block)
            .expect("the buffer was just loaded");
        inode.write(&mut buf.data[at..at + INODE_SIZE]);
        buf.inodes_stale |= 1 << slot;
        buf.inodes_first = ino - slot;
        Ok(())
    }

    /// Computes the checksums that changes left for later.
    fn seal_pending(&mut self) {
        if self.root_stale {
            self.root_stale = false;
            if let Some(buf) = self.cache.get_mut(&ROOT_BLOCK) {
                self.root.write(&mut buf.data);
                buf.sum = Sum::Stale;
            }
        }
        for block in &self.txn {
            if let Some(buf) = self.cache.get_mut(block) {
                if buf.sum == Sum::Stale {
                    seal(&mut buf.data);
                    buf.sum = Sum::Good;
                }
                for slot in 0..INODES_PER_BLOCK {
                    if buf.inodes_stale & (1 << slot) != 0 {
                        let at = slot as usize * INODE_SIZE;
                        Inode::seal(buf.inodes_first + slot, &mut buf.data[at..at + INODE_SIZE]);
                    }
                }
                buf.inodes_good |= buf.inodes_stale;
                buf.inodes_stale = 0;
            }
        }
    }

    /// Puts the root block in the running transaction. An operation
    /// changes the root several times (a count, the head of a list), so
    /// the block itself is written by [`Fs::seal_pending`].
    fn store_root(&mut self) -> Result<(), FsError> {
        if !self.root_stale {
            self.rewrite(ROOT_BLOCK)?;
            self.root_stale = true;
        }
        Ok(())
    }

    /// Runs a change to the file system. An I/O error or corruption found
    /// on the way may have left the change half made in memory, so from
    /// then on nothing more is written: what is on the disk stays at the
    /// last transaction.
    fn change<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, FsError>) -> Result<T, FsError> {
        self.writable()?;
        // An operation changes a bounded number of blocks; a transaction
        // must fit the journal with room to spare.
        if journal_cost(self.txn.len()) > self.txn_limit() {
            if self.committing {
                return Err(FsError::Busy);
            }
            self.commit()?;
        }
        let result = f(self);
        if let Err(FsError::Io(_) | FsError::Corrupt(_)) = result {
            self.failed = true;
        }
        result
    }

    /// Journal blocks a transaction may take before it is committed on the
    /// spot.
    fn txn_limit(&self) -> u64 {
        (self.sb.journal_blocks - 1) / 4
    }

    // ----- Blocks -----

    fn set_bitmap(&mut self, start: u64, len: u64, used: bool) -> Result<(), FsError> {
        let mut block = start;
        let end = start + len;
        while block < end {
            let index = block / BITS_PER_BLOCK;
            let upto = end.min((index + 1) * BITS_PER_BLOCK);
            let data = self.modify(BITMAP_START + index)?;
            for b in block..upto {
                let bit = b % BITS_PER_BLOCK;
                let mask = 1u8 << (bit % 8);
                let byte = &mut data[(bit / 8) as usize];
                if (*byte & mask != 0) == used {
                    return Err(FsError::Corrupt("the bitmap disagrees with the trees"));
                }
                if used { *byte |= mask } else { *byte &= !mask }
            }
            block = upto;
        }
        Ok(())
    }

    /// Checks that an operation which may need metadata blocks can get
    /// them, before it changes anything.
    fn need_headroom(&self) -> Result<(), FsError> {
        if self.alloc.free() < HEADROOM + self.held {
            Err(FsError::NoSpace)
        } else {
            Ok(())
        }
    }

    /// Allocates one block for metadata, in the running transaction.
    fn alloc_meta(&mut self) -> Result<u64, FsError> {
        let (block, _) = self.alloc.allocate(None, 1).ok_or(FsError::NoSpace)?;
        self.set_bitmap(block, 1, true)?;
        Ok(block)
    }

    /// Frees blocks in the running transaction. They stay unavailable
    /// until nothing durable can refer to them.
    fn free_blocks(&mut self, start: u64, len: u64, meta: bool) -> Result<(), FsError> {
        self.set_bitmap(start, len, false)?;
        if meta {
            // The block leaves the transaction: its contents no longer
            // matter, and writing them later could overwrite a new owner.
            for block in start..start + len {
                self.txn.remove(&block);
                self.base.remove(&block);
                self.cache.remove(&block);
            }
        }
        self.txn_freed.push(Freed { start, len, meta });
        Ok(())
    }

    /// Reserves up to `want` contiguous blocks for file data, near `goal`
    /// if given. The blocks are held in memory only: the caller writes the
    /// data and then calls [`Fs::map`], or gives them back with
    /// [`Fs::unreserve`].
    pub fn reserve(&mut self, goal: Option<u64>, want: u64) -> Result<(u64, u64), FsError> {
        self.writable()?;
        let kept = HEADROOM + self.held;
        if self.alloc.free() < kept + 1 {
            return Err(FsError::NoSpace);
        }
        let want = want
            .min(self.alloc.free() - kept)
            .min(u64::from(EXTENT_MAX));
        self.alloc.allocate(goal, want).ok_or(FsError::NoSpace)
    }

    /// Gives back blocks from [`Fs::reserve`] that were not mapped.
    pub fn unreserve(&mut self, start: u64, len: u64) {
        self.alloc.release(start, len);
    }

    // ----- Commit and checkpoint -----

    /// Whether the running transaction has anything in it.
    pub fn dirty(&self) -> bool {
        !self.txn.is_empty()
    }

    /// Journal blocks in use, and the journal's capacity.
    pub fn journal_usage(&self) -> (u64, u64) {
        let ring = self.sb.journal_blocks - 1;
        (
            (self.head + ring - self.tail) % ring + u64::from(self.head_minis > 0),
            ring,
        )
    }

    /// Moves the head past a block that holds one-sector transactions.
    fn leave_minis(&mut self) {
        if self.head_minis > 0 {
            self.head = ring_next(self.head, 1, self.sb.journal_blocks);
            self.head_minis = 0;
        }
    }

    /// Closes the running transaction and returns what must be written to
    /// make it durable, or `None` if there is nothing to commit. The
    /// caller runs the plan (it may do so without holding the file
    /// system's lock) and reports back with [`Fs::complete_commit`]. One
    /// plan at a time.
    pub fn prepare_commit(&mut self, now_ns: u64) -> Result<Option<CommitPlan>, FsError> {
        self.writable()?;
        if self.committing {
            return Err(FsError::Busy);
        }
        if self.txn.is_empty() {
            return Ok(None);
        }
        let cost = journal_cost(self.txn.len());
        let (used, ring) = self.journal_usage();
        // The ring is never filled to the last block: a head that caught
        // up with the tail would read as an empty journal, and the next
        // transaction would be written over ones that are still needed.
        if cost >= ring {
            self.failed = true;
            return Err(FsError::Corrupt("a transaction outgrew the journal"));
        }
        if used + cost >= ring {
            self.checkpoint()?;
        }
        self.seal_pending();
        let blocks: Vec<(u64, Arc<[u8]>)> = core::mem::take(&mut self.txn)
            .into_iter()
            .map(|block| (block, Arc::from(&self.cache[&block].data[..])))
            .collect();
        let seq = self.next_seq;
        let key = journal::journal_key(&self.sb);
        let base = core::mem::take(&mut self.base);
        let mut journal = Vec::new();
        // With the flush before the journal the data is in place when
        // the transaction is, and needs no copy.
        let mut preflush = core::mem::take(&mut self.txn_data);
        let mut tails: Vec<DataRun> = core::mem::take(&mut self.tails)
            .into_iter()
            .map(|tail| tail.run)
            .collect();
        if preflush {
            tails.clear();
        }
        let mut record = journal::encode_mini(&key, seq, &blocks, &base, &tails, now_ns);
        if record.is_none() && !tails.is_empty() {
            // Too much for a sector: the data is flushed first instead.
            preflush = true;
            tails.clear();
            record = journal::encode_mini(&key, seq, &blocks, &base, &tails, now_ns);
        }
        self.tail_last = tails;
        let mini = match record {
            Some(record) => {
                let sector = (self.sb.journal_start + self.head) * BLOCK_SECTORS
                    + u64::from(self.head_minis);
                self.head_minis += 1;
                if self.head_minis == journal::MINI_PER_BLOCK {
                    self.leave_minis();
                }
                Some((sector, record))
            }
            None => {
                self.leave_minis();
                let mut pos = self.head;
                for data in journal::encode_transaction(&key, seq, &blocks, now_ns) {
                    journal.push((pos, data));
                    pos = ring_next(pos, 1, self.sb.journal_blocks);
                }
                self.head = pos;
                None
            }
        };
        self.next_seq += 1;
        self.committing = true;
        self.cut_committing = core::mem::take(&mut self.cut);
        let freed = core::mem::take(&mut self.txn_freed);
        Ok(Some(CommitPlan {
            seq,
            preflush,
            journal,
            mini,
            blocks,
            freed_data: freed
                .iter()
                .filter(|f| !f.meta)
                .map(|f| (f.start, f.len))
                .collect(),
            freed_meta: freed
                .iter()
                .filter(|f| f.meta)
                .map(|f| (f.start, f.len))
                .collect(),
            journal_start: self.sb.journal_start,
        }))
    }

    /// Records the outcome of a commit plan. After a failure the file
    /// system accepts no more changes: the transaction's blocks exist only
    /// in memory and may never be written in place.
    pub fn complete_commit(
        &mut self,
        plan: CommitPlan,
        result: Result<(), IoError>,
    ) -> Result<(), FsError> {
        self.committing = false;
        self.cut_committing.clear();
        if let Err(e) = result {
            self.failed = true;
            return Err(e.into());
        }
        for (block, data) in plan.blocks {
            self.pinned.insert(block, data);
        }
        // Freed data can be used again: the transaction that freed it is
        // durable. Freed metadata waits for the checkpoint, because an
        // older transaction still in the journal may hold a copy that a
        // replay would write over a new owner.
        for (start, len) in plan.freed_data {
            self.alloc.release(start, len);
        }
        self.limbo.extend(plan.freed_meta);
        Ok(())
    }

    /// The contents of data block `block` if the journal's last
    /// transaction changes them and the device is read-only, so that
    /// they could not be written in place when mounting.
    pub fn patched(&self, block: u64) -> Option<&[u8]> {
        self.patched.get(&block).map(|data| &data[..])
    }

    /// Whether any block of data is in that state.
    pub fn has_patched(&self) -> bool {
        !self.patched.is_empty()
    }

    /// Whether a transaction carries, or the last one written carried,
    /// bytes of data block `block`: whoever is about to write that block
    /// in place says so first, with [`Fs::before_write`].
    pub fn carries(&self, block: u64) -> bool {
        self.tail_last.iter().any(|run| run.block == block)
            || self.tails.iter().any(|tail| tail.run.block == block)
    }

    /// Makes sure a crash no longer puts back the data the last
    /// transaction carries: writes another transaction after it, empty
    /// if there is nothing to say. `Busy` while a commit is being
    /// written.
    pub fn retire_tails(&mut self) -> Result<(), FsError> {
        if self.tail_last.is_empty() {
            return Ok(());
        }
        if self.committing {
            return Err(FsError::Busy);
        }
        // The transaction that follows carries none itself.
        if !self.tails.is_empty() {
            self.tails.clear();
            self.txn_data = true;
        }
        if self.txn.is_empty() {
            self.change(|fs| fs.store_root())?;
        }
        self.commit()
    }

    /// Stops the running transaction from carrying data of file `ino`:
    /// the data is flushed before the transaction instead.
    fn drop_tail(&mut self, ino: u32) {
        let before = self.tails.len();
        self.tails.retain(|tail| tail.ino != ino);
        if self.tails.len() != before {
            self.txn_data = true;
        }
    }

    /// Makes the running transaction durable.
    pub fn commit(&mut self) -> Result<(), FsError> {
        self.commit_at(0)
    }

    /// As [`Fs::commit`], recording the time in the journal.
    pub fn commit_at(&mut self, now_ns: u64) -> Result<(), FsError> {
        match self.prepare_commit(now_ns)? {
            Some(plan) => {
                let result = plan.run(&*self.dev);
                self.complete_commit(plan, result)
            }
            None => Ok(()),
        }
    }

    /// Makes everything written so far durable: commits if there is a
    /// transaction, and flushes the device either way, because data
    /// written in place needs no transaction.
    pub fn sync(&mut self) -> Result<(), FsError> {
        if self.read_only {
            return Ok(());
        }
        if self.failed {
            return Err(FsError::ReadOnly);
        }
        if self.txn.is_empty() {
            if let Err(e) = self.dev.flush() {
                self.failed = true;
                return Err(e.into());
            }
            return Ok(());
        }
        self.commit()
    }

    /// As [`Fs::sync`], with writes of data still under way: `settle`
    /// waits for them and is called before the flush that makes them
    /// durable, or not at all if this fails before it gets there.
    pub fn sync_with(
        &mut self,
        settle: &mut dyn FnMut() -> Result<(), IoError>,
    ) -> Result<(), FsError> {
        if self.read_only {
            return Ok(());
        }
        if self.failed {
            return Err(FsError::ReadOnly);
        }
        let result = match self.prepare_commit(0)? {
            Some(plan) => {
                let result = plan.run_with(&*self.dev, settle);
                return self.complete_commit(plan, result);
            }
            None => settle().and_then(|()| self.dev.flush()),
        };
        if let Err(e) = result {
            self.failed = true;
            return Err(e.into());
        }
        Ok(())
    }

    /// Writes every committed block to its place and empties the journal.
    pub fn checkpoint(&mut self) -> Result<(), FsError> {
        self.writable()?;
        if self.committing {
            return Err(FsError::Busy);
        }
        if self.pinned.is_empty() && self.tail == self.head && self.head_minis == 0 {
            return Ok(());
        }
        self.leave_minis();
        let blocks: Vec<(u64, Arc<[u8]>)> =
            self.pinned.iter().map(|(b, d)| (*b, d.clone())).collect();
        let result = (|| {
            write_sorted(&*self.dev, &blocks)?;
            self.dev.flush()?;
            // The header moves only once the blocks are durable in place,
            // and the space it frees is reused only once the header is
            // durable: otherwise a crash would find a tail that has been
            // written over.
            write_header(
                &*self.dev,
                &self.sb,
                JournalHeader {
                    tail_seq: self.next_seq,
                    tail_block: self.head,
                },
            )?;
            self.dev.flush()
        })();
        if let Err(e) = result {
            self.failed = true;
            return Err(e.into());
        }
        self.pinned.clear();
        // The journal is empty: nothing in it is put back by a crash.
        self.tail_last.clear();
        self.tail = self.head;
        self.tail_seq = self.next_seq;
        for (start, len) in core::mem::take(&mut self.limbo) {
            if self.dev.can_discard() && len >= journal::DISCARD_MIN {
                // Nothing is lost if this fails: the blocks are free.
                let _ = self.dev.discard(start * BLOCK_SECTORS, len * BLOCK_SECTORS);
            }
            self.alloc.release(start, len);
        }
        Ok(())
    }

    /// Commits, checkpoints and leaves the journal empty: what a clean
    /// shutdown does.
    pub fn unmount(mut self) -> Result<(), FsError> {
        if self.read_only {
            return Ok(());
        }
        self.sync()?;
        self.checkpoint()
    }
}

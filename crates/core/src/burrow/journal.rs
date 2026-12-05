//! The journal: how a group of metadata blocks changes all at once.
//!
//! A transaction is written to the journal as one or more chunks, each a
//! descriptor block listing where its blocks belong followed by the blocks
//! themselves, and then a commit block with a keyed hash of everything
//! before it. A transaction counts only if its commit block is there and
//! the hash matches, so a transaction cut short by a crash is ignored
//! as a whole. The blocks are written to their real places later (a
//! checkpoint); until then the journal is the only durable copy.
//!
//! The journal is a ring. Block 0 holds the header, which says where the
//! oldest transaction that still matters starts and its sequence number.
//! Sequence numbers only grow, so a block left over from an earlier lap of
//! the ring is never mistaken for the next transaction.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::FsError;
use super::format::*;
use crate::block::{BlockDevice, IoError};

/// Reads block `block` of the file system.
pub fn read_block(dev: &dyn BlockDevice, block: u64, buf: &mut [u8]) -> Result<(), IoError> {
    dev.read(block * BLOCK_SECTORS, buf)
}

/// Writes whole blocks starting at block `block`.
pub fn write_blocks(dev: &dyn BlockDevice, block: u64, buf: &[u8]) -> Result<(), IoError> {
    dev.write(block * BLOCK_SECTORS, buf)
}

/// Blocks per request when a run of blocks is written at once: 1 MiB, well
/// under the 4 MiB the VMM contract allows.
const RUN_MAX: usize = 256;

/// Writes `(block, contents)` pairs sorted by block, joining neighbours
/// into one request.
pub fn write_sorted(dev: &dyn BlockDevice, blocks: &[(u64, Arc<[u8]>)]) -> Result<(), IoError> {
    let mut i = 0;
    while i < blocks.len() {
        let mut j = i + 1;
        while j < blocks.len() && j - i < RUN_MAX && blocks[j].0 == blocks[j - 1].0 + 1 {
            j += 1;
        }
        if j - i == 1 {
            write_blocks(dev, blocks[i].0, &blocks[i].1)?;
        } else {
            let mut run = Vec::with_capacity((j - i) * BLOCK);
            for (_, data) in &blocks[i..j] {
                run.extend_from_slice(data);
            }
            write_blocks(dev, blocks[i].0, &run)?;
        }
        i = j;
    }
    Ok(())
}

/// The position after `pos` in a ring of `journal_blocks` whose block 0 is
/// the header.
pub fn ring_next(pos: u64, by: u64, journal_blocks: u64) -> u64 {
    (pos - 1 + by) % (journal_blocks - 1) + 1
}

/// The key of the hash that covers a transaction: particular to this
/// file system. A device that is formatted again keeps the old journal's
/// blocks, and one of them could sit exactly where the new journal expects
/// its next transaction, with the right sequence number; under another key
/// its hash does not match.
pub fn journal_key(sb: &Superblock) -> [u8; 16] {
    let mut key = sb.uuid;
    for (i, byte) in sb.created_ns.to_le_bytes().iter().enumerate() {
        key[i] ^= byte;
    }
    key
}

/// Journal blocks a transaction of `blocks` metadata blocks takes.
pub fn journal_cost(blocks: usize) -> u64 {
    (blocks + blocks.div_ceil(DESC_TARGETS) + 1) as u64
}

/// The journal blocks of a transaction, in order, for the metadata blocks
/// given as `(target, contents)`.
///
/// `key` ties the transaction to this file system (see [`journal_key`]).
pub fn encode_transaction(
    key: &[u8; 16],
    seq: u64,
    blocks: &[(u64, Arc<[u8]>)],
    time_ns: u64,
) -> Vec<Arc<[u8]>> {
    let mut out: Vec<Arc<[u8]>> = Vec::with_capacity(journal_cost(blocks.len()) as usize);
    let mut hash = SipHash::new(key);
    let chunks = blocks.chunks(DESC_TARGETS).count();
    for (n, chunk) in blocks.chunks(DESC_TARGETS).enumerate() {
        let mut desc = vec![0u8; BLOCK];
        put_u32(&mut desc, 0, DESC_MAGIC);
        put_u64(&mut desc, 8, seq);
        put_u32(&mut desc, 16, chunk.len() as u32);
        put_u32(&mut desc, 20, u32::from(n + 1 < chunks));
        for (i, (target, _)) in chunk.iter().enumerate() {
            put_u64(&mut desc, 32 + i * 8, *target);
        }
        seal(&mut desc);
        hash.write(&desc);
        out.push(desc.into());
        for (_, data) in chunk {
            hash.write(data);
            out.push(data.clone());
        }
    }
    let mut commit = vec![0u8; BLOCK];
    put_u32(&mut commit, 0, COMMIT_MAGIC);
    put_u64(&mut commit, 8, seq);
    put_u32(&mut commit, 16, blocks.len() as u32);
    put_u64(&mut commit, 24, hash.finish());
    put_u64(&mut commit, 32, time_ns);
    seal(&mut commit);
    out.push(commit.into());
    out
}

/// What the journal holds after a crash.
pub struct Replay {
    /// The newest committed contents of every block the journal has.
    pub blocks: BTreeMap<u64, Arc<[u8]>>,
    /// Transactions found.
    pub transactions: u64,
    /// The sequence number the next transaction takes.
    pub next_seq: u64,
    /// Where the next transaction goes.
    pub head: u64,
}

/// Reads the transaction that starts at ring position `pos` if it is whole
/// and has sequence number `seq`. Returns its blocks and where it ends.
fn read_transaction(
    dev: &dyn BlockDevice,
    sb: &Superblock,
    mut pos: u64,
    seq: u64,
) -> Result<Option<(Vec<(u64, Arc<[u8]>)>, u64)>, FsError> {
    let ring = sb.journal_blocks;
    let mut found: Vec<(u64, Arc<[u8]>)> = Vec::new();
    let mut hash = SipHash::new(&journal_key(sb));
    let mut walked = 0u64;
    let mut block = vec![0u8; BLOCK];
    loop {
        read_block(dev, sb.journal_start + pos, &mut block)?;
        if !sealed(&block, DESC_MAGIC) || get_u64(&block, 8) != seq {
            return Ok(None);
        }
        let count = get_u32(&block, 16) as usize;
        let more = get_u32(&block, 20) & 1 == 1;
        walked += count as u64 + 1;
        // A transaction longer than the ring cannot have been written.
        if count == 0 || count > DESC_TARGETS || walked + 1 > ring - 1 {
            return Ok(None);
        }
        hash.write(&block);
        let targets: Vec<u64> = (0..count).map(|i| get_u64(&block, 32 + i * 8)).collect();
        pos = ring_next(pos, 1, ring);
        for target in targets {
            // The journal never holds the superblock or itself: a
            // descriptor that says so was not written by this code.
            if target < ROOT_BLOCK
                || target >= sb.blocks
                || (sb.journal_start..sb.data_start()).contains(&target)
            {
                return Ok(None);
            }
            let mut data = vec![0u8; BLOCK];
            read_block(dev, sb.journal_start + pos, &mut data)?;
            hash.write(&data);
            found.push((target, data.into()));
            pos = ring_next(pos, 1, ring);
        }
        if !more {
            break;
        }
    }
    read_block(dev, sb.journal_start + pos, &mut block)?;
    if !sealed(&block, COMMIT_MAGIC)
        || get_u64(&block, 8) != seq
        || get_u32(&block, 16) as usize != found.len()
        || !sum_matches(get_u64(&block, 24), || hash.finish())
    {
        return Ok(None);
    }
    Ok(Some((found, ring_next(pos, 1, ring))))
}

/// Reads every whole transaction from the journal's tail on.
pub fn replay(dev: &dyn BlockDevice, sb: &Superblock) -> Result<Replay, FsError> {
    let mut sector = [0u8; 512];
    dev.read(sb.journal_start * BLOCK_SECTORS, &mut sector)?;
    let header = JournalHeader::decode(&sector, sb.journal_blocks).map_err(FsError::Corrupt)?;
    let mut out = Replay {
        blocks: BTreeMap::new(),
        transactions: 0,
        next_seq: header.tail_seq,
        head: header.tail_block,
    };
    // Each transaction takes at least three blocks, which bounds the walk
    // whatever the journal contains.
    while out.transactions < sb.journal_blocks {
        match read_transaction(dev, sb, out.head, out.next_seq)? {
            Some((blocks, end)) => {
                for (target, data) in blocks {
                    out.blocks.insert(target, data);
                }
                out.transactions += 1;
                out.next_seq += 1;
                out.head = end;
            }
            None => break,
        }
    }
    Ok(out)
}

/// Writes the journal header. The caller flushes.
pub fn write_header(
    dev: &dyn BlockDevice,
    sb: &Superblock,
    header: JournalHeader,
) -> Result<(), IoError> {
    let mut block = vec![0u8; BLOCK];
    block[..512].copy_from_slice(&header.encode());
    write_blocks(dev, sb.journal_start, &block)
}

/// Everything needed to make a transaction durable without touching the
/// file system's state in memory: the kernel runs it outside its lock.
pub struct CommitPlan {
    pub(super) seq: u64,
    /// Whether data that the transaction refers to may still be in the
    /// device's cache, so that the device must be flushed before the
    /// journal is written.
    pub(super) preflush: bool,
    /// The journal blocks, each with the ring position it goes to.
    pub(super) journal: Vec<(u64, Arc<[u8]>)>,
    /// The metadata blocks, for the checkpoint to come.
    pub(super) blocks: Vec<(u64, Arc<[u8]>)>,
    /// Data extents the transaction freed, to discard once it is durable.
    pub(super) freed_data: Vec<(u64, u64)>,
    pub(super) freed_meta: Vec<(u64, u64)>,
    pub(super) journal_start: u64,
}

/// A freed extent is worth a discard request from this many blocks.
pub const DISCARD_MIN: u64 = 16;

impl CommitPlan {
    /// The sequence number of the transaction.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Metadata blocks in the transaction.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Writes the transaction and makes it durable.
    ///
    /// Data first: with `preflush`, the device is flushed before the
    /// journal is written, so a transaction that is found after a crash
    /// never points at data that was lost. Then the journal and a second
    /// flush. Only after that are freed blocks discarded.
    pub fn run(&self, dev: &dyn BlockDevice) -> Result<(), IoError> {
        if self.preflush {
            dev.flush()?;
        }
        let absolute: Vec<(u64, Arc<[u8]>)> = self
            .journal
            .iter()
            .map(|(pos, data)| (self.journal_start + pos, data.clone()))
            .collect();
        // The ring wraps at most once: two sorted runs.
        let wrap = absolute
            .windows(2)
            .position(|w| w[1].0 < w[0].0)
            .map_or(absolute.len(), |i| i + 1);
        write_sorted(dev, &absolute[..wrap])?;
        write_sorted(dev, &absolute[wrap..])?;
        dev.flush()?;
        if dev.can_discard() {
            for (start, len) in &self.freed_data {
                if *len >= DISCARD_MIN {
                    // A discard that fails loses nothing: the blocks are
                    // free either way.
                    let _ = dev.discard(start * BLOCK_SECTORS, len * BLOCK_SECTORS);
                }
            }
        }
        Ok(())
    }
}

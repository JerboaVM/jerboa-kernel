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
//! A transaction that changes few bytes of few blocks, which is what a
//! write that is synced or a new name comes to, is written as one sector
//! instead: the bytes that changed and where they go, with the same keyed
//! hash. A sector is written whole or not at all, and up to eight of
//! these follow each other in one block of the ring. Writing 512 bytes
//! rather than three blocks is what makes a small `fsync` cheap, on a
//! host whose cache works in pages larger than a block most of all.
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

/// Bytes of a transaction written as one sector.
pub const MINI_LEN: usize = 512;
/// Such transactions that fit one block of the ring.
pub const MINI_PER_BLOCK: u8 = (BLOCK / MINI_LEN) as u8;
const MINI_HEAD: usize = 32;
/// Bytes that say where a run of changed bytes goes.
const MINI_RANGE: usize = 12;
/// A transaction of more blocks than this is not worth comparing.
const MINI_BLOCKS: usize = 8;

/// The transaction as one sector, if it fits: for each block the bytes
/// that differ from `base`, its contents as of the transaction before.
/// A block without a known base, such as one just allocated, takes the
/// transaction out of this form.
///
/// Layout: magic, the number of runs (`u16` at 4), the bytes in use
/// (`u16` at 6), the sequence number, the time, the keyed hash of the
/// bytes in use at 24 (computed with the field as zero); then per run the
/// block (`u64`), the offset in it and the length (`u16` each); then the
/// bytes of every run, in order.
pub fn encode_mini(
    key: &[u8; 16],
    seq: u64,
    blocks: &[(u64, Arc<[u8]>)],
    base: &BTreeMap<u64, Option<Arc<[u8]>>>,
    tails: &[DataRun],
    time_ns: u64,
) -> Option<[u8; MINI_LEN]> {
    if blocks.len() > MINI_BLOCKS {
        return None;
    }
    let mut runs: Vec<(u64, usize, usize)> = Vec::new();
    let mut need = MINI_HEAD
        + tails
            .iter()
            .map(|t| MINI_RANGE + t.bytes.len())
            .sum::<usize>();
    if need > MINI_LEN {
        return None;
    }
    for (block, new) in blocks {
        let old = base.get(block)?.as_ref()?;
        let mut at = 0;
        while at < BLOCK {
            if at % 8 == 0 && at + 8 <= BLOCK && old[at..at + 8] == new[at..at + 8] {
                at += 8;
                continue;
            }
            if old[at] == new[at] {
                at += 1;
                continue;
            }
            // The run goes on over bytes that did not change while
            // starting another run would cost more than carrying them.
            let mut end = at + 1;
            let mut i = end;
            while i < BLOCK && i - end < MINI_RANGE {
                if old[i] != new[i] {
                    end = i + 1;
                }
                i += 1;
            }
            need += MINI_RANGE + (end - at);
            if need > MINI_LEN {
                return None;
            }
            runs.push((*block, at, end - at));
            at = end;
        }
    }
    let mut out = [0u8; MINI_LEN];
    put_u32(&mut out, 0, MINI_MAGIC);
    put_u16(&mut out, 4, (runs.len() + tails.len()) as u16);
    put_u16(&mut out, 6, need as u16);
    put_u64(&mut out, 8, seq);
    put_u64(&mut out, 16, time_ns);
    let mut data = MINI_HEAD + (runs.len() + tails.len()) * MINI_RANGE;
    for (n, (block, at, len)) in runs.iter().enumerate() {
        let head = MINI_HEAD + n * MINI_RANGE;
        put_u64(&mut out, head, *block);
        put_u16(&mut out, head + 8, *at as u16);
        put_u16(&mut out, head + 10, *len as u16);
        let new = &blocks
            .iter()
            .find(|(b, _)| b == block)
            .expect("the run came from this block")
            .1;
        out[data..data + len].copy_from_slice(&new[*at..at + len]);
        data += len;
    }
    for (n, tail) in tails.iter().enumerate() {
        let head = MINI_HEAD + (runs.len() + n) * MINI_RANGE;
        put_u64(&mut out, head, tail.block);
        put_u16(&mut out, head + 8, tail.at as u16 | MINI_DATA);
        put_u16(&mut out, head + 10, tail.bytes.len() as u16);
        out[data..data + tail.bytes.len()].copy_from_slice(&tail.bytes);
        data += tail.bytes.len();
    }
    let mut hash = SipHash::new(key);
    hash.write(&out[..need]);
    put_u64(&mut out, 24, hash.finish());
    Some(out)
}

/// Bytes of a file's data that a one-sector transaction carries: the
/// ones the transaction makes part of the file by growing it, inside a
/// block the file already had. They are written in place as well; the
/// copy here is what lets the transaction be written without the device
/// being flushed first (see `Fs::written`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRun {
    /// The device block.
    pub block: u64,
    /// Where in the block the bytes go.
    pub at: usize,
    pub bytes: Vec<u8>,
}

/// Set in the offset of a run that holds data of a file.
const MINI_DATA: u16 = 0x8000;

/// A run of a one-sector transaction: block, offset in it, bytes, and
/// whether they are data of a file.
type MiniRecord<'a> = (u64, usize, &'a [u8], bool);

/// A block of a transaction read back from the ring: its number and the
/// bytes to put there.
type Replayed = (u64, Arc<[u8]>);

/// The runs of the one-sector transaction in `sector`, as `(block,
/// offset, bytes)`, if it is one, is whole and has sequence number `seq`.
fn decode_mini<'a>(sb: &Superblock, sector: &'a [u8], seq: u64) -> Option<Vec<MiniRecord<'a>>> {
    if get_u32(sector, 0) != MINI_MAGIC || get_u64(sector, 8) != seq {
        return None;
    }
    let (count, used) = (get_u16(sector, 4) as usize, get_u16(sector, 6) as usize);
    let mut data = MINI_HEAD + count * MINI_RANGE;
    if used > MINI_LEN || data > used {
        return None;
    }
    let stored = get_u64(sector, 24);
    let matches = sum_matches(stored, || {
        let mut copy = [0u8; MINI_LEN];
        copy[..used].copy_from_slice(&sector[..used]);
        put_u64(&mut copy, 24, 0);
        let mut hash = SipHash::new(&journal_key(sb));
        hash.write(&copy[..used]);
        hash.finish()
    });
    if !matches {
        return None;
    }
    let mut runs = Vec::with_capacity(count);
    for n in 0..count {
        let head = MINI_HEAD + n * MINI_RANGE;
        let block = get_u64(sector, head);
        let is_data = get_u16(sector, head + 8) & MINI_DATA != 0;
        let at = (get_u16(sector, head + 8) & !MINI_DATA) as usize;
        let len = get_u16(sector, head + 10) as usize;
        // As for a whole block: never the superblock or the journal, and
        // never outside the block or the record. Data is never where the
        // file system keeps its own blocks from the start.
        if block < ROOT_BLOCK
            || block >= sb.blocks
            || (sb.journal_start..sb.data_start()).contains(&block)
            || (is_data && block < sb.data_start())
            || at + len > BLOCK
            || data + len > used
        {
            return None;
        }
        runs.push((block, at, &sector[data..data + len], is_data));
        data += len;
    }
    Some(runs)
}

/// Applies the one-sector transactions of the ring block at `pos`, the
/// first of which must have sequence number `seq`, to `blocks`. Returns
/// how many there were. `data` is left with the data the last of them
/// carries.
fn read_minis(
    dev: &dyn BlockDevice,
    sb: &Superblock,
    pos: u64,
    seq: u64,
    blocks: &mut BTreeMap<u64, Arc<[u8]>>,
    data: &mut Vec<DataRun>,
) -> Result<u64, FsError> {
    let mut ring_block = vec![0u8; BLOCK];
    read_block(dev, sb.journal_start + pos, &mut ring_block)?;
    let mut found = 0;
    for sector in ring_block.chunks_exact(MINI_LEN) {
        let Some(runs) = decode_mini(sb, sector, seq + found) else {
            break;
        };
        data.clear();
        for (block, at, bytes, is_data) in runs {
            if is_data {
                data.push(DataRun {
                    block,
                    at,
                    bytes: bytes.to_vec(),
                });
                continue;
            }
            // The bytes go over the block as the transactions before
            // this one left it.
            let mut data = vec![0u8; BLOCK];
            match blocks.get(&block) {
                Some(known) => data.copy_from_slice(known),
                None => read_block(dev, block, &mut data)?,
            }
            data[at..at + bytes.len()].copy_from_slice(bytes);
            blocks.insert(block, data.into());
        }
        found += 1;
    }
    Ok(found)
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
    /// Data of files that the last transaction carries. Only the last:
    /// a transaction is written once the one before is durable together
    /// with the data it carries, which was written in place before the
    /// flush that made it so. The copies in older transactions are of
    /// bytes that are in place already and may have been written over
    /// since.
    pub data: Vec<DataRun>,
}

/// Reads the transaction that starts at ring position `pos` if it is whole
/// and has sequence number `seq`. Returns its blocks and where it ends.
fn read_transaction(
    dev: &dyn BlockDevice,
    sb: &Superblock,
    mut pos: u64,
    seq: u64,
) -> Result<Option<(Vec<Replayed>, u64)>, FsError> {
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
        data: Vec::new(),
    };
    // A block of the ring holds at most eight transactions, which bounds
    // the walk whatever the journal contains.
    while out.transactions < sb.journal_blocks * u64::from(MINI_PER_BLOCK) {
        let minis = read_minis(
            dev,
            sb,
            out.head,
            out.next_seq,
            &mut out.blocks,
            &mut out.data,
        )?;
        if minis > 0 {
            // Whatever follows starts at the next block: a block is not
            // returned to once a transaction was written elsewhere.
            out.transactions += minis;
            out.next_seq += minis;
            out.head = ring_next(out.head, 1, sb.journal_blocks);
            continue;
        }
        match read_transaction(dev, sb, out.head, out.next_seq)? {
            Some((blocks, end)) => {
                for (target, data) in blocks {
                    out.blocks.insert(target, data);
                }
                out.data.clear();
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
    /// Instead of them, for a transaction that fits one: the sector of
    /// the device and what goes there.
    pub(super) mini: Option<(u64, [u8; MINI_LEN])>,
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
        self.run_with(dev, &mut || Ok(()))
    }

    /// As [`CommitPlan::run`], for a caller with writes of data under
    /// way that the transaction is about: `settle` waits for them. It is
    /// called once, before the flush that must cover them: the first if
    /// the data has to be there before the journal says so, and
    /// otherwise the only one, with the journal written meanwhile.
    pub fn run_with(
        &self,
        dev: &dyn BlockDevice,
        settle: &mut dyn FnMut() -> Result<(), IoError>,
    ) -> Result<(), IoError> {
        if self.preflush {
            settle()?;
            dev.flush()?;
        }
        if let Some((sector, record)) = &self.mini {
            dev.write(*sector, record)?;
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
        if !self.preflush {
            settle()?;
        }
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

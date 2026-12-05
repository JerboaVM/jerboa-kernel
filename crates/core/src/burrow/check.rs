//! The consistency checker: everything the file system's structures must
//! agree on, checked from scratch.
//!
//! The crash bench runs it on every disk a crash could leave, after the
//! mount has recovered it: recovery is correct when what it leaves is
//! indistinguishable from a file system that never crashed. The same
//! check is what the host tool offers as `fsck`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::tree::TreeItem;
use super::{Fs, FsError};

/// What a check found in a consistent file system.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    pub files: u32,
    pub directories: u32,
    pub others: u32,
    /// Blocks holding file data.
    pub data_blocks: u64,
    /// Blocks holding directories, extent nodes and inodes.
    pub meta_blocks: u64,
    pub free_blocks: u64,
}

struct Usage {
    used: Vec<u64>,
    blocks: u64,
}

impl Usage {
    fn mark(&mut self, start: u64, len: u64) -> Result<(), FsError> {
        if start.checked_add(len).is_none_or(|end| end > self.blocks) {
            return Err(FsError::Corrupt("a pointer leads outside the file system"));
        }
        for block in start..start + len {
            let (word, bit) = ((block / 64) as usize, block % 64);
            if self.used[word] >> bit & 1 == 1 {
                return Err(FsError::Corrupt("a block has two owners"));
            }
            self.used[word] |= 1 << bit;
        }
        Ok(())
    }

    fn is_used(&self, block: u64) -> bool {
        self.used[(block / 64) as usize] >> (block % 64) & 1 == 1
    }
}

fn bad<T>(why: &'static str) -> Result<T, FsError> {
    Err(FsError::Corrupt(why))
}

impl Fs {
    /// Marks the blocks of the tree under `root` and returns its extents.
    fn check_tree(
        &mut self,
        root: &Node,
        owner: u32,
        usage: &mut Usage,
        nodes: &mut u64,
    ) -> Result<Vec<Entry>, FsError> {
        let mut extents = Vec::new();
        self.tree_walk(root, owner, &mut |item| match item {
            TreeItem::Node(block) => {
                *nodes += 1;
                usage.mark(block, 1)
            }
            TreeItem::Extent(e) => {
                if extents
                    .last()
                    .is_some_and(|p: &Entry| u64::from(p.key) + u64::from(p.len) > u64::from(e.key))
                {
                    return Err(FsError::Corrupt("a file's extents overlap"));
                }
                usage.mark(e.ptr, u64::from(e.len))?;
                extents.push(e);
                Ok(())
            }
        })?;
        Ok(extents)
    }

    /// Checks the whole file system. It must have no transaction running:
    /// call it after a mount or a commit.
    pub fn check(&mut self) -> Result<Report, FsError> {
        // The check reads blocks as they would be on disk.
        self.seal_pending();
        let mut report = Report::default();
        let mut usage = Usage {
            used: vec![0; self.sb.blocks.div_ceil(64) as usize],
            blocks: self.sb.blocks,
        };
        usage.mark(0, self.sb.data_start())?;

        // The inode file.
        let inode_file = self.root.inode_file.clone();
        let root = Node::decode_root(&inode_file.body, self.sb.blocks).map_err(FsError::Corrupt)?;
        let extents = self.check_tree(&root, INODE_FILE, &mut usage, &mut report.meta_blocks)?;
        let inode_blocks: u64 = extents.iter().map(|e| u64::from(e.len)).sum();
        report.meta_blocks += inode_blocks;
        let mut next = 0u64;
        for e in &extents {
            if u64::from(e.key) != next {
                return Err(FsError::Corrupt("the inode file has a hole"));
            }
            next += u64::from(e.len);
        }
        if inode_blocks != u64::from(self.root.inodes / INODES_PER_BLOCK)
            || inode_file.blocks != inode_blocks
        {
            return bad("the inode file is not the size the root block says");
        }

        // Every inode.
        let mut live: BTreeMap<u32, Inode> = BTreeMap::new();
        let mut free: BTreeSet<u32> = BTreeSet::new();
        for ino in ROOT_INODE..self.root.inodes {
            let block = match self.tree_lookup(&root, INODE_FILE, ino / INODES_PER_BLOCK)? {
                super::Mapping::Mapped { physical, .. } => physical,
                super::Mapping::Hole { .. } => {
                    return Err(FsError::Corrupt("the inode file has a hole"));
                }
            };
            let at = (ino % INODES_PER_BLOCK) as usize * INODE_SIZE;
            let inode = Inode::decode(ino, &self.data(block)?[at..at + INODE_SIZE])
                .map_err(FsError::Corrupt)?;
            if inode.is_free() {
                free.insert(ino);
            } else {
                live.insert(ino, inode);
            }
        }
        if live.len() != self.root.live_inodes as usize {
            return bad("the count of inodes in use is wrong");
        }
        if !live
            .get(&ROOT_INODE)
            .is_some_and(|root| root.is_dir() && root.parent == ROOT_INODE && root.nlink >= 2)
        {
            return bad("there is no root directory");
        }

        // The list of free inodes holds exactly the free ones.
        let mut at = self.root.free_head;
        let mut listed = BTreeSet::new();
        while at != 0 {
            if !free.contains(&at) || !listed.insert(at) {
                return bad("the list of free inodes is damaged");
            }
            at = self.iget_raw_for_check(at)?.next;
        }
        if listed != free {
            return bad("a free inode is not on the free list");
        }

        // Each inode's blocks, and each directory's entries.
        let mut links: BTreeMap<u32, u32> = BTreeMap::new();
        let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (ino, inode) in &live {
            match inode.kind() {
                S_IFREG => report.files += 1,
                S_IFDIR => report.directories += 1,
                S_IFLNK | S_IFIFO | S_IFSOCK | S_IFCHR | S_IFBLK => report.others += 1,
                _ => return bad("an inode has no known type"),
            }
            if !inode.has_extents() {
                if inode.blocks != 0 {
                    return bad("an inode without extents counts blocks");
                }
                continue;
            }
            let root = Node::decode_root(&inode.body, self.sb.blocks).map_err(FsError::Corrupt)?;
            let mut nodes = 0;
            let extents = self.check_tree(&root, *ino, &mut usage, &mut nodes)?;
            report.meta_blocks += nodes;
            let blocks: u64 = extents.iter().map(|e| u64::from(e.len)).sum();
            if blocks != inode.blocks {
                return bad("an inode's block count is not what its extents hold");
            }
            let end = extents
                .last()
                .map_or(0, |e| u64::from(e.key) + u64::from(e.len));
            if end > inode.size.div_ceil(BLOCK as u64) {
                return bad("a file has blocks past its end");
            }
            if !inode.is_dir() {
                report.data_blocks += blocks;
                continue;
            }
            report.meta_blocks += blocks;
            if inode.size % BLOCK as u64 != 0 || blocks != inode.size / BLOCK as u64 {
                return bad("a directory has a hole or a ragged end");
            }
            let mut seen = BTreeSet::new();
            for e in &extents {
                for i in 0..u64::from(e.len) {
                    let block = self.data(e.ptr + i)?.to_vec();
                    for record in dir_records(&block).map_err(FsError::Corrupt)? {
                        if record.ino == 0 {
                            // A removed name does not stay on the disk.
                            let space = &block[record.offset + 6..record.offset + record.size];
                            if space.iter().any(|b| *b != 0) {
                                return bad("free space in a directory is not empty");
                            }
                            continue;
                        }
                        if !seen.insert(record.name.to_vec()) {
                            return bad("a directory holds a name twice");
                        }
                        let Some(target) = live.get(&record.ino) else {
                            return bad("a directory entry points to a free inode");
                        };
                        if record.kind != (target.mode >> 12) as u8 {
                            return bad("a directory entry has the wrong type");
                        }
                        *links.entry(record.ino).or_default() += 1;
                        if target.is_dir() {
                            if target.parent != *ino {
                                return bad(
                                    "a directory's parent is not the directory that holds it",
                                );
                            }
                            children.entry(*ino).or_default().push(record.ino);
                        }
                    }
                }
            }
        }

        // Link counts and orphans.
        let mut orphans = BTreeSet::new();
        for (ino, inode) in &live {
            let named = links.get(ino).copied().unwrap_or(0);
            let expected = if inode.is_dir() {
                if named > 1 || (*ino == ROOT_INODE && named != 0) {
                    return bad("a directory has more than one name");
                }
                if named == 0 && *ino != ROOT_INODE {
                    0
                } else {
                    2 + children.get(ino).map_or(0, |c| c.len() as u32)
                }
            } else {
                named
            };
            if inode.nlink != expected {
                return bad("an inode's link count is not the number of its names");
            }
            if inode.orphan {
                orphans.insert(*ino);
            }
            if (inode.nlink == 0) != inode.orphan {
                return bad(
                    "an inode without names is not marked for removal, or one with names is",
                );
            }
        }
        let mut at = self.root.orphan_head;
        let mut listed = BTreeSet::new();
        while at != 0 {
            if !orphans.contains(&at) || !listed.insert(at) {
                return bad("the orphan list is damaged");
            }
            at = live[&at].next;
        }
        if listed != orphans {
            return bad("an orphan is not on the orphan list");
        }

        // Every directory with a name hangs from the root.
        let mut reached = 0u32;
        let mut queue = vec![ROOT_INODE];
        while let Some(dir) = queue.pop() {
            reached += 1;
            queue.extend(children.get(&dir).into_iter().flatten().copied());
        }
        if reached
            != report.directories - orphans.iter().filter(|ino| live[ino].is_dir()).count() as u32
        {
            return bad("a directory is not reachable from the root");
        }

        // The bitmap says exactly what the walk found.
        for index in 0..self.sb.bitmap_blocks {
            let data = self.data(BITMAP_START + index)?.to_vec();
            for bit in 0..BITS_PER_BLOCK {
                let block = index * BITS_PER_BLOCK + bit;
                let marked = data[(bit / 8) as usize] >> (bit % 8) & 1 == 1;
                let expected = block >= self.sb.blocks || usage.is_used(block);
                if marked && !expected {
                    return bad("the bitmap holds a block nothing uses");
                }
                if !marked && expected {
                    return bad("the bitmap frees a block in use");
                }
                if block < self.sb.blocks && !marked {
                    report.free_blocks += 1;
                }
            }
        }
        Ok(report)
    }

    fn iget_raw_for_check(&mut self, ino: u32) -> Result<Inode, FsError> {
        let root = Node::decode_root(&self.root.inode_file.body, self.sb.blocks)
            .map_err(FsError::Corrupt)?;
        let block = match self.tree_lookup(&root, INODE_FILE, ino / INODES_PER_BLOCK)? {
            super::Mapping::Mapped { physical, .. } => physical,
            super::Mapping::Hole { .. } => {
                return Err(FsError::Corrupt("the inode file has a hole"));
            }
        };
        let at = (ino % INODES_PER_BLOCK) as usize * INODE_SIZE;
        Inode::decode(ino, &self.data(block)?[at..at + INODE_SIZE]).map_err(FsError::Corrupt)
    }
}

//! Inodes, directories and files: the operations the kernel's file layer
//! and the host tools call.
//!
//! Every operation that changes something follows one rule so that it
//! either happens or does not: first everything that can fail for a reason
//! the caller may cause (a name that exists, a full disk), then the
//! changes, which fail only if the disk does.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::journal::{DataRun, read_block, write_blocks};
use super::tree::Mapping;
use super::{Fs, FsError, HEADROOM, Tail};

/// Where a name is in its directory.
#[derive(Debug, Clone, Copy)]
struct Slot {
    ino: u32,
    kind: u8,
    /// Logical block of the directory.
    block: u32,
    offset: u16,
}

/// A directory's names in memory, built the first time it is searched.
/// On disk a directory is a list of records; this is what makes a lookup
/// in a large one fast.
pub(super) struct DirIndex {
    names: BTreeMap<Vec<u8>, Slot>,
    /// The largest free record of each block.
    room: Vec<u16>,
}

/// An entry returned by [`Fs::readdir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: Vec<u8>,
    pub ino: u32,
    /// The file type bits of the mode shifted down by 12 (`DT_*`).
    pub kind: u8,
    /// The cookie that continues the listing after this entry.
    pub next: u64,
}

/// Attributes to change; `None` leaves one as it is.
#[derive(Debug, Clone, Copy, Default)]
pub struct SetAttr {
    /// Permission bits (the low 12 bits of the mode).
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<u64>,
    pub mtime: Option<u64>,
}

/// Where a run of a file's blocks is on the device: see [`Fs::place`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// The first logical block.
    pub block: u32,
    /// The device block it is at.
    pub physical: u64,
    pub len: u32,
    /// Reserved for this caller and not part of the file yet.
    pub new: bool,
}

/// The result of removing a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unlinked {
    pub ino: u32,
    /// The inode has no names left. Its blocks are freed by
    /// [`Fs::release`], which the caller invokes once nothing has it open;
    /// if the machine dies first, the next mount does it.
    pub last: bool,
}

fn check_name(name: &[u8]) -> Result<(), FsError> {
    if name.len() > NAME_MAX {
        return Err(FsError::NameTooLong);
    }
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(FsError::Invalid);
    }
    Ok(())
}

/// The largest file in bytes.
pub const FILE_MAX: u64 = (FILE_BLOCKS_MAX + 1) * BLOCK as u64;

/// Blocks of the inode file whose place is remembered (512 KiB of memory).
const INODE_MAP_MAX: usize = 1 << 16;

impl Fs {
    // ----- Inodes -----

    fn inode_file_root(&self) -> Result<Node, FsError> {
        Node::decode_root(&self.root.inode_file.body, self.sb.blocks).map_err(FsError::Corrupt)
    }

    fn inode_block(&mut self, ino: u32) -> Result<u64, FsError> {
        if ino < ROOT_INODE || ino >= self.root.inodes {
            return Err(FsError::NotFound);
        }
        let index = (ino / INODES_PER_BLOCK) as usize;
        if let Some(&physical) = self.inode_map.get(index)
            && physical != 0
        {
            return Ok(physical);
        }
        let root = self.inode_file_root()?;
        let physical = match self.tree_lookup(&root, INODE_FILE, ino / INODES_PER_BLOCK)? {
            Mapping::Mapped { physical, .. } => physical,
            Mapping::Hole { .. } => return Err(FsError::Corrupt("the inode file has a hole")),
        };
        // The number of inodes comes from the disk: what is remembered is
        // bounded whatever it says, and the rest is looked up each time.
        if index < INODE_MAP_MAX {
            if self.inode_map.len() <= index {
                self.inode_map.resize(index + 1, 0);
            }
            self.inode_map[index] = physical;
        }
        Ok(physical)
    }

    fn iget_raw(&mut self, ino: u32) -> Result<Inode, FsError> {
        let block = self.inode_block(ino)?;
        self.inode_at(block, ino)
    }

    fn iget(&mut self, ino: u32) -> Result<Inode, FsError> {
        let inode = self.iget_raw(ino)?;
        if inode.is_free() {
            Err(FsError::NotFound)
        } else {
            Ok(inode)
        }
    }

    fn iput(&mut self, ino: u32, inode: &Inode) -> Result<(), FsError> {
        let block = self.inode_block(ino)?;
        self.put_inode_at(block, ino, inode)
    }

    fn update(&mut self, ino: u32, f: impl FnOnce(&mut Inode)) -> Result<(), FsError> {
        let mut inode = self.iget(ino)?;
        f(&mut inode);
        self.iput(ino, &inode)
    }

    fn extent_root(&self, inode: &Inode) -> Result<Node, FsError> {
        if !inode.has_extents() {
            return Err(FsError::Invalid);
        }
        Node::decode_root(&inode.body, self.sb.blocks).map_err(FsError::Corrupt)
    }

    /// Adds a block of free inodes to the inode file.
    fn grow_inodes(&mut self) -> Result<(), FsError> {
        let first = self.root.inodes;
        if first > u32::MAX - 2 * INODES_PER_BLOCK {
            return Err(FsError::NoSpace);
        }
        let block = self.alloc_meta()?;
        let chain = self.root.free_head;
        let data = self.fresh(block)?;
        for i in 0..INODES_PER_BLOCK {
            let next = if i + 1 < INODES_PER_BLOCK {
                first + i + 1
            } else {
                chain
            };
            let at = i as usize * INODE_SIZE;
            Inode::free(next, 0).encode(first + i, &mut data[at..at + INODE_SIZE]);
        }
        let mut root = self.inode_file_root()?;
        self.tree_insert(
            &mut root,
            INODE_FILE,
            Entry {
                key: first / INODES_PER_BLOCK,
                len: 1,
                ptr: block,
            },
        )?;
        self.root.inode_file.body = root.encode_root();
        self.root.inode_file.size = self.root.inode_file.size.saturating_add(BLOCK as u64);
        // Counters read from the disk are not trusted to leave room: a
        // damaged one must not turn into a panic.
        self.root.inode_file.blocks = self.root.inode_file.blocks.saturating_add(1);
        self.root.inodes = self.root.inodes.saturating_add(INODES_PER_BLOCK);
        self.root.free_head = first;
        self.store_root()
    }

    /// Takes a free inode number. The caller has checked the headroom.
    fn alloc_inode(&mut self) -> Result<(u32, u32), FsError> {
        if self.root.free_head == 0 {
            self.grow_inodes()?;
        }
        let ino = self.root.free_head;
        let free = self.iget_raw(ino)?;
        if !free.is_free() {
            return Err(FsError::Corrupt("the list of free inodes holds one in use"));
        }
        self.root.free_head = free.next;
        self.root.live_inodes = self.root.live_inodes.saturating_add(1);
        let generation = self.root.next_generation;
        self.root.next_generation = generation.wrapping_add(1);
        self.store_root()?;
        Ok((ino, generation))
    }

    fn free_inode(&mut self, ino: u32) -> Result<(), FsError> {
        self.iput(ino, &Inode::free(self.root.free_head, 0))?;
        self.root.free_head = ino;
        // A count from the disk, like the others: it may be too low.
        self.root.live_inodes = self.root.live_inodes.saturating_sub(1);
        self.store_root()
    }

    fn orphan_add(&mut self, ino: u32, inode: &mut Inode) -> Result<(), FsError> {
        inode.orphan = true;
        inode.next = self.root.orphan_head;
        self.root.orphan_head = ino;
        self.store_root()
    }

    fn orphan_remove(&mut self, ino: u32, inode: &mut Inode) -> Result<(), FsError> {
        if !inode.orphan {
            return Ok(());
        }
        if self.root.orphan_head == ino {
            self.root.orphan_head = inode.next;
            self.store_root()?;
        } else {
            let mut at = self.root.orphan_head;
            // The list is as long as the inodes being removed; the bound
            // stops a loop made by corruption.
            for _ in 0..self.root.inodes {
                let mut prev = self.iget_raw(at)?;
                if prev.next == ino {
                    prev.next = inode.next;
                    self.iput(at, &prev)?;
                    at = 0;
                    break;
                }
                at = prev.next;
                if at == 0 {
                    return Err(FsError::Corrupt("an orphan is not on the orphan list"));
                }
            }
            if at != 0 {
                return Err(FsError::Corrupt("the orphan list loops"));
            }
        }
        inode.orphan = false;
        inode.next = 0;
        Ok(())
    }

    /// Frees everything an inode with no names holds, and the inode.
    fn destroy(&mut self, ino: u32, mut inode: Inode) -> Result<(), FsError> {
        if inode.has_extents() {
            let mut root = self.extent_root(&inode)?;
            self.tree_truncate(&mut root, ino, 0, inode.is_dir())?;
        }
        self.orphan_remove(ino, &mut inode)?;
        self.dirs.remove(&ino);
        // The number will be used again, by a file that was never cut.
        self.cut.remove(&ino);
        self.unpromise(ino, 0);
        self.free_inode(ino)
    }

    /// Finishes what a crash interrupted: inodes that had lost their last
    /// name but not yet their blocks.
    pub(super) fn finish_orphans(&mut self) -> Result<(), FsError> {
        let mut guard = self.root.inodes;
        while self.root.orphan_head != 0 {
            if guard == 0 {
                return Err(FsError::Corrupt("the orphan list loops"));
            }
            guard -= 1;
            let ino = self.root.orphan_head;
            let mut inode = self.iget(ino)?;
            if !inode.orphan {
                return Err(FsError::Corrupt(
                    "the orphan list holds an inode that is not one",
                ));
            }
            if inode.nlink == 0 {
                self.destroy(ino, inode)?;
            } else {
                self.orphan_remove(ino, &mut inode)?;
                self.iput(ino, &inode)?;
            }
        }
        if self.dirty() {
            self.commit()?;
        }
        Ok(())
    }

    /// Frees an inode whose last name was removed, once nothing has it
    /// open. Does nothing if it still has a name.
    pub fn release(&mut self, ino: u32) -> Result<(), FsError> {
        self.change(|fs| {
            let inode = fs.iget(ino)?;
            if inode.nlink != 0 {
                return Ok(());
            }
            fs.destroy(ino, inode)
        })
    }

    /// The attributes of an inode.
    pub fn getattr(&mut self, ino: u32) -> Result<Inode, FsError> {
        self.iget(ino)
    }

    pub fn setattr(&mut self, ino: u32, attr: &SetAttr, now_ns: u64) -> Result<(), FsError> {
        self.change(|fs| {
            fs.update(ino, |inode| {
                if let Some(mode) = attr.mode {
                    inode.mode = inode.kind() | (mode & 0o7777);
                }
                if let Some(uid) = attr.uid {
                    inode.uid = uid;
                }
                if let Some(gid) = attr.gid {
                    inode.gid = gid;
                }
                if let Some(atime) = attr.atime {
                    inode.atime = atime;
                }
                if let Some(mtime) = attr.mtime {
                    inode.mtime = mtime;
                }
                inode.ctime = now_ns;
            })
        })
    }

    // ----- Directories -----

    fn dir_block(&mut self, dir: u32, inode: &Inode, block: u32) -> Result<u64, FsError> {
        let root = self.extent_root(inode)?;
        match self.tree_lookup(&root, dir, block)? {
            Mapping::Mapped { physical, .. } => Ok(physical),
            Mapping::Hole { .. } => Err(FsError::Corrupt("a directory has a hole")),
        }
    }

    fn dir_blocks(inode: &Inode) -> Result<u32, FsError> {
        if !inode.size.is_multiple_of(BLOCK as u64)
            || inode.size / BLOCK as u64 > u64::from(u32::MAX)
        {
            return Err(FsError::Corrupt("a directory's size is not whole blocks"));
        }
        Ok((inode.size / BLOCK as u64) as u32)
    }

    /// Makes sure the names of directory `dir` are in memory.
    fn index(&mut self, dir: u32, inode: &Inode) -> Result<(), FsError> {
        if !inode.is_dir() {
            return Err(FsError::NotDir);
        }
        if self.dirs.contains_key(&dir) {
            return Ok(());
        }
        let mut index = DirIndex {
            names: BTreeMap::new(),
            room: Vec::new(),
        };
        for block in 0..Self::dir_blocks(inode)? {
            let physical = self.dir_block(dir, inode, block)?;
            let mut room = 0;
            for record in dir_records_parsed(self.sealed_data(physical, DIR_MAGIC, DIR_SUM)?)
                .map_err(FsError::Corrupt)?
            {
                if record.ino == 0 {
                    room = room.max(record.size as u16);
                } else if index
                    .names
                    .insert(
                        record.name.to_vec(),
                        Slot {
                            ino: record.ino,
                            kind: record.kind,
                            block,
                            offset: record.offset as u16,
                        },
                    )
                    .is_some()
                {
                    return Err(FsError::Corrupt("a directory holds a name twice"));
                }
            }
            index.room.push(room);
        }
        self.dirs.insert(dir, index);
        Ok(())
    }

    fn find(&mut self, dir: u32, inode: &Inode, name: &[u8]) -> Result<Option<Slot>, FsError> {
        self.index(dir, inode)?;
        Ok(self.dirs[&dir].names.get(name).copied())
    }

    /// Looks `name` up in directory `dir`. Returns the inode and its type
    /// (`DT_*`).
    pub fn lookup(&mut self, dir: u32, name: &[u8]) -> Result<Option<(u32, u8)>, FsError> {
        let inode = self.iget(dir)?;
        Ok(self
            .find(dir, &inode, name)?
            .map(|slot| (slot.ino, slot.kind)))
    }

    /// The directory that holds directory `dir`: what `..` means.
    pub fn parent(&mut self, dir: u32) -> Result<u32, FsError> {
        let inode = self.iget(dir)?;
        if inode.is_dir() {
            Ok(inode.parent)
        } else {
            Err(FsError::NotDir)
        }
    }

    /// Adds a name to a directory. The caller has checked that the name
    /// is new and that there is headroom.
    fn dir_add(&mut self, dir: u32, name: &[u8], ino: u32, kind: u8) -> Result<(), FsError> {
        let mut inode = self.iget(dir)?;
        self.index(dir, &inode)?;
        let need = dirent_size(name.len());
        let block = match self.dirs[&dir]
            .room
            .iter()
            .position(|room| *room as usize >= need)
        {
            Some(block) => block as u32,
            None => {
                let block = Self::dir_blocks(&inode)?;
                if block == u32::MAX {
                    return Err(FsError::NoSpace);
                }
                let physical = self.alloc_meta()?;
                self.fresh(physical)?;
                empty_dir_block_unsealed(self.rewrite(physical)?);
                let mut root = self.extent_root(&inode)?;
                self.tree_insert(
                    &mut root,
                    dir,
                    Entry {
                        key: block,
                        len: 1,
                        ptr: physical,
                    },
                )?;
                inode.body = root.encode_root();
                inode.size = inode.size.saturating_add(BLOCK as u64);
                inode.blocks = inode.blocks.saturating_add(1);
                self.iput(dir, &inode)?;
                self.dirs
                    .get_mut(&dir)
                    .expect("the index was just built")
                    .room
                    .push((BLOCK - DIR_HEADER) as u16);
                block
            }
        };
        let physical = self.dir_block(dir, &inode, block)?;
        let data = self.sealed_modify(physical, DIR_MAGIC, DIR_SUM)?;
        // One walk finds the first free record that fits and the largest
        // of the others, which with what is left of this one is the room
        // the block has afterwards.
        let mut found = None;
        let mut room = 0;
        let mut at = DIR_HEADER;
        while at < BLOCK {
            let (size, owner) = dir_span(data, at).map_err(FsError::Corrupt)?;
            if owner == 0 {
                if found.is_none() && size >= need {
                    found = Some((at, size));
                } else {
                    room = room.max(size);
                }
            }
            at += size;
        }
        let (offset, size) = found.ok_or(FsError::Corrupt(
            "a directory block has less room than it had",
        ))?;
        put_dir_record(data, offset, need, ino, kind, name);
        if size > need {
            // What is left was free space already: zeros after a header.
            put_dir_record(data, offset + need, 8, 0, 0, b"");
            put_dir_size(data, offset + need, size - need);
        }
        let room = room.max(size - need) as u16;
        let index = self.dirs.get_mut(&dir).expect("the index was just built");
        index.room[block as usize] = room;
        index.names.insert(
            name.to_vec(),
            Slot {
                ino,
                kind,
                block,
                offset: offset as u16,
            },
        );
        Ok(())
    }

    /// Removes a name from a directory. The caller has found it.
    fn dir_remove(&mut self, dir: u32, name: &[u8]) -> Result<(), FsError> {
        let inode = self.iget(dir)?;
        let slot = self.find(dir, &inode, name)?.ok_or(FsError::NotFound)?;
        let physical = self.dir_block(dir, &inode, slot.block)?;
        let data = self.sealed_modify(physical, DIR_MAGIC, DIR_SUM)?;
        // The walk goes as far as the record after the one removed: it
        // frees the record and joins it to the free records on either
        // side, so that the space can hold a longer name. The room the
        // rest of the block has is already known.
        let target = slot.offset as usize;
        // The free record that ends where the walk is, if there is one.
        let mut before: Option<(usize, usize)> = None;
        let mut gone: Option<(usize, usize)> = None;
        // The free record that starts where the one removed ends.
        let mut after: Option<usize> = None;
        let mut removed = 0;
        let mut at = DIR_HEADER;
        while at < BLOCK {
            let (size, owner) = dir_span(data, at).map_err(FsError::Corrupt)?;
            if let Some((start, held)) = gone {
                if owner == 0 {
                    gone = Some((start, held + size));
                    after = Some(at);
                }
                break;
            }
            if at == target {
                if owner != slot.ino {
                    break;
                }
                let (start, held) = before.take().unwrap_or((at, 0));
                gone = Some((start, held + size));
                removed = size;
            } else if owner != 0 {
                before = None;
            } else {
                before = Some((at, size));
            }
            at += size;
        }
        let (start, size) =
            gone.ok_or(FsError::Corrupt("a directory entry is not where it was"))?;
        // Free space is zeros after its header, and the records joined
        // here already were: only what the name held and the header that
        // is no longer one are cleared.
        data[target..target + removed].fill(0);
        if let Some(after) = after {
            data[after..after + 8].fill(0);
        }
        put_dir_record(data, start, 8, 0, 0, b"");
        put_dir_size(data, start, size);
        let index = self.dirs.get_mut(&dir).expect("the index was just used");
        let room = index.room[slot.block as usize].max(size as u16);
        let index = self.dirs.get_mut(&dir).expect("the index was just used");
        index.room[slot.block as usize] = room;
        index.names.remove(name);
        Ok(())
    }

    /// Lists a directory from `cookie` (0 to start), up to `max` entries.
    /// `.` and `..` are not stored and not returned.
    pub fn readdir(&mut self, dir: u32, cookie: u64, max: usize) -> Result<Vec<DirEntry>, FsError> {
        let inode = self.iget(dir)?;
        if !inode.is_dir() {
            return Err(FsError::NotDir);
        }
        let blocks = Self::dir_blocks(&inode)?;
        let mut out = Vec::new();
        let mut block = (cookie / BLOCK as u64).min(u64::from(blocks)) as u32;
        let mut from = (cookie % BLOCK as u64) as usize;
        while block < blocks && out.len() < max {
            let physical = self.dir_block(dir, &inode, block)?;
            for record in dir_records_parsed(self.sealed_data(physical, DIR_MAGIC, DIR_SUM)?)
                .map_err(FsError::Corrupt)?
            {
                if record.ino == 0 || record.offset < from {
                    continue;
                }
                if out.len() == max {
                    return Ok(out);
                }
                out.push(DirEntry {
                    name: record.name.to_vec(),
                    ino: record.ino,
                    kind: record.kind,
                    next: u64::from(block) * BLOCK as u64 + (record.offset + record.size) as u64,
                });
            }
            block += 1;
            from = 0;
        }
        Ok(out)
    }

    // ----- Names -----

    /// Creates a file, a directory, a FIFO, a socket or a device node.
    /// `mode` carries the type and the permissions.
    #[allow(
        clippy::too_many_arguments,
        reason = "the arguments of mknod, as the system call gives them"
    )]
    pub fn create(
        &mut self,
        dir: u32,
        name: &[u8],
        mode: u16,
        uid: u32,
        gid: u32,
        rdev: u32,
        now_ns: u64,
    ) -> Result<u32, FsError> {
        check_name(name)?;
        if !matches!(
            mode & S_IFMT,
            S_IFREG | S_IFDIR | S_IFIFO | S_IFSOCK | S_IFCHR | S_IFBLK
        ) {
            return Err(FsError::Invalid);
        }
        self.change(|fs| fs.create_inode(dir, name, mode, uid, gid, rdev, now_ns, None))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_inode(
        &mut self,
        dir: u32,
        name: &[u8],
        mode: u16,
        uid: u32,
        gid: u32,
        rdev: u32,
        now_ns: u64,
        inline: Option<&[u8]>,
    ) -> Result<u32, FsError> {
        let parent = self.iget(dir)?;
        if !parent.is_dir() {
            return Err(FsError::NotDir);
        }
        if parent.nlink == 0 {
            // The directory was removed while someone had it open.
            return Err(FsError::NotFound);
        }
        if self.find(dir, &parent, name)?.is_some() {
            return Err(FsError::Exists);
        }
        let is_dir = mode & S_IFMT == S_IFDIR;
        if is_dir && parent.nlink == u32::MAX {
            return Err(FsError::TooManyLinks);
        }
        self.need_headroom()?;

        let (ino, generation) = self.alloc_inode()?;
        let mut inode = Inode::free(0, generation);
        inode.mode = mode;
        inode.nlink = if is_dir { 2 } else { 1 };
        inode.uid = uid;
        inode.gid = gid;
        inode.rdev = rdev;
        inode.atime = now_ns;
        inode.mtime = now_ns;
        inode.ctime = now_ns;
        inode.btime = now_ns;
        if is_dir {
            inode.parent = dir;
        }
        match inline {
            Some(target) => {
                inode.flags = INODE_INLINE;
                inode.size = target.len() as u64;
                inode.body[..target.len()].copy_from_slice(target);
            }
            None => inode.body = Node::empty().encode_root(),
        }
        self.iput(ino, &inode)?;
        self.dir_add(dir, name, ino, (mode >> 12) as u8)?;
        self.update(dir, |parent| {
            if is_dir {
                parent.nlink = parent.nlink.saturating_add(1);
            }
            parent.mtime = now_ns;
            parent.ctime = now_ns;
        })?;
        Ok(ino)
    }

    /// Creates a symbolic link to `target`.
    pub fn symlink(
        &mut self,
        dir: u32,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
        now_ns: u64,
    ) -> Result<u32, FsError> {
        check_name(name)?;
        if target.is_empty() || target.len() >= BLOCK || target.contains(&0) {
            return Err(FsError::Invalid);
        }
        self.change(|fs| {
            let mode = S_IFLNK | 0o777;
            if target.len() <= INODE_BODY {
                return fs.create_inode(dir, name, mode, uid, gid, 0, now_ns, Some(target));
            }
            let ino = fs.create_inode(dir, name, mode, uid, gid, 0, now_ns, None)?;
            fs.write_data(ino, 0, target, now_ns)?;
            Ok(ino)
        })
    }

    /// The target of a symbolic link.
    pub fn readlink(&mut self, ino: u32) -> Result<Vec<u8>, FsError> {
        let inode = self.iget(ino)?;
        if inode.kind() != S_IFLNK {
            return Err(FsError::Invalid);
        }
        if inode.flags & INODE_INLINE != 0 {
            return Ok(inode.body[..inode.size as usize].to_vec());
        }
        if inode.size >= BLOCK as u64 {
            return Err(FsError::Corrupt("a symbolic link is longer than a path"));
        }
        let mut target = vec![0u8; inode.size as usize];
        self.read_data(ino, &inode, 0, &mut target)?;
        Ok(target)
    }

    /// Gives inode `ino`, which is not a directory, another name.
    pub fn link(&mut self, ino: u32, dir: u32, name: &[u8], now_ns: u64) -> Result<(), FsError> {
        check_name(name)?;
        self.change(|fs| {
            let inode = fs.iget(ino)?;
            let parent = fs.iget(dir)?;
            if inode.is_dir() {
                return Err(FsError::Invalid);
            }
            if inode.nlink == 0 || parent.nlink == 0 {
                return Err(FsError::NotFound);
            }
            if inode.nlink == u32::MAX {
                return Err(FsError::TooManyLinks);
            }
            if fs.find(dir, &parent, name)?.is_some() {
                return Err(FsError::Exists);
            }
            fs.need_headroom()?;
            fs.dir_add(dir, name, ino, (inode.mode >> 12) as u8)?;
            fs.update(ino, |inode| {
                inode.nlink = inode.nlink.saturating_add(1);
                inode.ctime = now_ns;
            })?;
            fs.update(dir, |parent| {
                parent.mtime = now_ns;
                parent.ctime = now_ns;
            })
        })
    }

    /// Drops one name of `ino` that has just left directory `dir`.
    fn drop_link(&mut self, dir: u32, ino: u32, now_ns: u64) -> Result<Unlinked, FsError> {
        let mut inode = self.iget(ino)?;
        let was_dir = inode.is_dir();
        inode.nlink = if was_dir {
            0
        } else {
            inode.nlink.saturating_sub(1)
        };
        inode.ctime = now_ns;
        let last = inode.nlink == 0;
        if last {
            self.orphan_add(ino, &mut inode)?;
        }
        self.iput(ino, &inode)?;
        self.update(dir, |parent| {
            if was_dir {
                parent.nlink = parent.nlink.saturating_sub(1);
            }
            parent.mtime = now_ns;
            parent.ctime = now_ns;
        })?;
        Ok(Unlinked { ino, last })
    }

    /// Whether directory `ino` has no entries.
    fn is_empty_dir(&mut self, ino: u32, inode: &Inode) -> Result<bool, FsError> {
        self.index(ino, inode)?;
        Ok(self.dirs[&ino].names.is_empty())
    }

    /// Removes a name: a file's with `dir_wanted` false (`unlink`), an
    /// empty directory's with it true (`rmdir`).
    pub fn unlink(
        &mut self,
        dir: u32,
        name: &[u8],
        dir_wanted: bool,
        now_ns: u64,
    ) -> Result<Unlinked, FsError> {
        self.change(|fs| {
            let parent = fs.iget(dir)?;
            let slot = fs.find(dir, &parent, name)?.ok_or(FsError::NotFound)?;
            let inode = fs.iget(slot.ino)?;
            match (inode.is_dir(), dir_wanted) {
                (true, false) => return Err(FsError::IsDir),
                (false, true) => return Err(FsError::NotDir),
                (true, true) if !fs.is_empty_dir(slot.ino, &inode)? => {
                    return Err(FsError::NotEmpty);
                }
                _ => {}
            }
            fs.dir_remove(dir, name)?;
            fs.drop_link(dir, slot.ino, now_ns)
        })
    }

    /// Moves a name, replacing whatever has the new one. Returns what was
    /// replaced, if anything was.
    pub fn rename(
        &mut self,
        old_dir: u32,
        old_name: &[u8],
        new_dir: u32,
        new_name: &[u8],
        now_ns: u64,
    ) -> Result<Option<Unlinked>, FsError> {
        check_name(new_name)?;
        self.change(|fs| {
            let from = fs.iget(old_dir)?;
            let to = fs.iget(new_dir)?;
            if to.is_dir() && to.nlink == 0 {
                return Err(FsError::NotFound);
            }
            let source = fs
                .find(old_dir, &from, old_name)?
                .ok_or(FsError::NotFound)?;
            let target = fs.find(new_dir, &to, new_name)?;
            if target.is_some_and(|t| t.ino == source.ino) {
                // Two names of the same file: POSIX says nothing happens.
                return Ok(None);
            }
            let inode = fs.iget(source.ino)?;
            let moves_dir = inode.is_dir() && old_dir != new_dir;
            if moves_dir {
                // A directory cannot move into itself or below itself.
                let mut at = new_dir;
                let mut guard = fs.root.inodes;
                while at != ROOT_INODE {
                    if at == source.ino {
                        return Err(FsError::Invalid);
                    }
                    at = fs.parent(at)?;
                    guard -= 1;
                    if guard == 0 {
                        return Err(FsError::Corrupt("the directory tree loops"));
                    }
                }
                if target.is_none() && to.nlink == u32::MAX {
                    return Err(FsError::TooManyLinks);
                }
            }
            if let Some(target) = target {
                let existing = fs.iget(target.ino)?;
                match (inode.is_dir(), existing.is_dir()) {
                    (false, true) => return Err(FsError::IsDir),
                    (true, false) => return Err(FsError::NotDir),
                    (true, true) if !fs.is_empty_dir(target.ino, &existing)? => {
                        return Err(FsError::NotEmpty);
                    }
                    _ => {}
                }
            }
            fs.need_headroom()?;

            let replaced = match target {
                Some(target) => {
                    fs.dir_remove(new_dir, new_name)?;
                    Some(fs.drop_link(new_dir, target.ino, now_ns)?)
                }
                None => None,
            };
            fs.dir_remove(old_dir, old_name)?;
            fs.dir_add(new_dir, new_name, source.ino, source.kind)?;
            if moves_dir {
                fs.update(old_dir, |d| d.nlink = d.nlink.saturating_sub(1))?;
                fs.update(new_dir, |d| d.nlink = d.nlink.saturating_add(1))?;
            }
            fs.update(source.ino, |inode| {
                if moves_dir {
                    inode.parent = new_dir;
                }
                inode.ctime = now_ns;
            })?;
            for dir in [old_dir, new_dir] {
                fs.update(dir, |d| {
                    d.mtime = now_ns;
                    d.ctime = now_ns;
                })?;
            }
            Ok(replaced)
        })
    }

    // ----- File data -----

    /// What is at logical block `block` of file `ino`.
    pub fn mapping(&mut self, ino: u32, block: u32) -> Result<Mapping, FsError> {
        let inode = self.iget(ino)?;
        let root = self.extent_root(&inode)?;
        self.tree_lookup(&root, ino, block)
    }

    /// Every extent of file `ino` as `(logical block, physical block,
    /// length)`, in order.
    pub fn extents(&mut self, ino: u32) -> Result<Vec<(u32, u64, u32)>, FsError> {
        let inode = self.iget(ino)?;
        let root = self.extent_root(&inode)?;
        Ok(self
            .tree_extents(&root, ino)?
            .into_iter()
            .map(|e| (e.key, e.ptr, e.len))
            .collect())
    }

    /// The best place for the next extent of file `ino`: right after its
    /// last block.
    pub fn goal(&mut self, ino: u32) -> Result<Option<u64>, FsError> {
        let inode = self.iget(ino)?;
        let root = self.extent_root(&inode)?;
        self.tree_goal(&root, ino)
    }

    fn map_inode(
        &mut self,
        ino: u32,
        inode: &mut Inode,
        block: u32,
        physical: u64,
        len: u32,
    ) -> Result<(), FsError> {
        if len == 0 || len > EXTENT_MAX || u64::from(block) + u64::from(len) > FILE_BLOCKS_MAX + 1 {
            return Err(FsError::Invalid);
        }
        let mut root = self.extent_root(inode)?;
        match self.tree_lookup(&root, ino, block)? {
            Mapping::Hole { until }
                if until.is_none_or(|u| u64::from(u) >= u64::from(block) + u64::from(len)) => {}
            _ => return Err(FsError::Invalid),
        }
        self.need_headroom()?;
        self.set_bitmap(physical, u64::from(len), true)?;
        self.tree_insert(
            &mut root,
            ino,
            Entry {
                key: block,
                len,
                ptr: physical,
            },
        )?;
        inode.body = root.encode_root();
        inode.blocks = inode.blocks.saturating_add(u64::from(len));
        // The transaction now points at data the device may still hold in
        // its cache: it must be flushed before the journal is written.
        self.txn_data = true;
        Ok(())
    }

    /// Makes `len` blocks from [`Fs::reserve`], whose data the caller has
    /// written, part of file `ino` at logical block `block`, which must be
    /// a hole, and grows the file to `size` if that is larger.
    pub fn map(
        &mut self,
        ino: u32,
        block: u32,
        physical: u64,
        len: u32,
        size: u64,
        now_ns: u64,
    ) -> Result<(), FsError> {
        self.change(|fs| {
            let mut inode = fs.iget(ino)?;
            if inode.kind() != S_IFREG || size > FILE_MAX {
                return Err(FsError::Invalid);
            }
            fs.map_inode(ino, &mut inode, block, physical, len)?;
            if size > inode.size {
                inode.size = size;
            }
            inode.mtime = now_ns;
            inode.ctime = now_ns;
            fs.iput(ino, &inode)
        })
    }

    /// Sets blocks aside for the holes file `ino` has among the `count`
    /// blocks from `block`: a write there ([`Fs::place`]) will not find
    /// the disk full because of what others wrote. All of them or, with
    /// `NoSpace`, none. Nothing changes on disk: the promise lasts until
    /// the holes are written, the file is cut or removed, or the machine
    /// ends.
    pub fn promise(&mut self, ino: u32, block: u32, count: u32) -> Result<(), FsError> {
        self.writable()?;
        let inode = self.iget(ino)?;
        if inode.kind() != S_IFREG {
            return Err(FsError::Invalid);
        }
        let end = u64::from(block) + u64::from(count);
        if end > FILE_BLOCKS_MAX + 1 {
            return Err(FsError::TooLarge);
        }
        let root = self.extent_root(&inode)?;
        let mut holes: Vec<(u32, u32)> = Vec::new();
        let mut blocks = 0;
        let mut at = u64::from(block);
        while at < end {
            match self.tree_lookup(&root, ino, at as u32)? {
                Mapping::Mapped { len, .. } => at += u64::from(len),
                Mapping::Hole { until } => {
                    let to = until.map_or(end, |until| u64::from(until).min(end));
                    let (from, to) = (at as u32, to as u32);
                    blocks += u64::from(to - from) - self.promised.count(ino, from, to);
                    holes.push((from, to));
                    at = u64::from(to);
                }
            }
        }
        if blocks == 0 {
            return Ok(());
        }
        if self.alloc.free() < HEADROOM + self.held + self.promised.cost(ino, blocks) {
            return Err(FsError::NoSpace);
        }
        for (from, to) in holes {
            self.held += self.promised.add(ino, from, to);
        }
        Ok(())
    }

    /// Gives up what file `ino` was promised from logical block `block`
    /// on: it was cut there.
    pub fn unpromise(&mut self, ino: u32, block: u32) {
        self.held -= self.promised.end(ino, block, u32::MAX);
    }

    /// Blocks set aside for file `ino` and not written yet.
    pub fn promised(&self, ino: u32) -> u64 {
        self.promised.of(ino)
    }

    /// Says where `count` blocks of file `ino` from logical block `block`
    /// are to be written: the blocks the file already has there, and, for
    /// its holes, blocks reserved now (near `goal`, or after the file's
    /// last block). This is what a cache calls when the application
    /// writes, so that a full disk is reported then and not later.
    ///
    /// Nothing changes on disk. The caller writes the data, in place, and
    /// then calls [`Fs::written`] with the new runs; a new run it will not
    /// write goes back with [`Fs::unplace`]. Asking twice for a hole
    /// reserves twice: the caller remembers what it was given.
    pub fn place(
        &mut self,
        ino: u32,
        block: u32,
        count: u32,
        goal: Option<u64>,
    ) -> Result<Vec<Run>, FsError> {
        self.writable()?;
        let inode = self.iget(ino)?;
        if inode.kind() != S_IFREG {
            return Err(FsError::Invalid);
        }
        if u64::from(block) + u64::from(count) > FILE_BLOCKS_MAX + 1 {
            return Err(FsError::TooLarge);
        }
        let root = self.extent_root(&inode)?;
        let mut runs: Vec<Run> = Vec::new();
        // Promises that these runs keep.
        let mut kept: Vec<(u32, u32)> = Vec::new();
        let mut goal = goal;
        let (mut at, end) = (block, block + count);
        while at < end {
            let found = self
                .tree_lookup(&root, ino, at)
                .and_then(|mapping| match mapping {
                    Mapping::Mapped { physical, len } => Ok(Run {
                        block: at,
                        physical,
                        len: len.min(end - at),
                        new: false,
                    }),
                    Mapping::Hole { until } => {
                        let want = until.map_or(end, |u| u.min(end)) - at;
                        let goal = match goal {
                            Some(goal) => Some(goal),
                            None => self.tree_goal(&root, ino)?,
                        };
                        // The run holds back a block for its extent, and
                        // the reservation must leave that one too.
                        // What the file was promised here is for it.
                        let own = self.promised.count(ino, at, at + want);
                        let spare = own > 0 && self.promised.take_spare(ino);
                        self.held = self.held + u64::from(!spare) - own;
                        let reserved = self.reserve(goal, u64::from(want));
                        self.held += own;
                        let (physical, got) = match reserved {
                            Ok(reserved) => reserved,
                            Err(e) => {
                                self.held -= 1;
                                return Err(e);
                            }
                        };
                        if own > 0 {
                            let got = at + got as u32;
                            self.promised
                                .each(ino, at, got, |from, to| kept.push((from, to)));
                            self.held -= self.promised.end(ino, at, got);
                        }
                        Ok(Run {
                            block: at,
                            physical,
                            len: got as u32,
                            new: true,
                        })
                    }
                });
            match found {
                Ok(run) => {
                    at += run.len;
                    // What follows goes right after, mapped or reserved.
                    goal = Some(run.physical + u64::from(run.len));
                    runs.push(run);
                }
                Err(e) => {
                    self.unplace(&runs);
                    for (from, to) in kept {
                        self.held += self.promised.add(ino, from, to);
                    }
                    return Err(e);
                }
            }
        }
        Ok(runs)
    }

    /// The blocks file `ino` has among the `count` from logical block
    /// `block`, in order; what is missing between them is holes. Reads
    /// only: this is how a cache finds what to read.
    pub fn locate(&mut self, ino: u32, block: u32, count: u32) -> Result<Vec<Run>, FsError> {
        let inode = self.iget(ino)?;
        if inode.kind() != S_IFREG {
            return Err(FsError::Invalid);
        }
        let root = self.extent_root(&inode)?;
        let mut runs = Vec::new();
        let end = u64::from(block) + u64::from(count);
        let mut at = u64::from(block);
        while at < end {
            match self.tree_lookup(&root, ino, at as u32)? {
                Mapping::Mapped { physical, len } => {
                    let len = u64::from(len).min(end - at) as u32;
                    runs.push(Run {
                        block: at as u32,
                        physical,
                        len,
                        new: false,
                    });
                    at += u64::from(len);
                }
                Mapping::Hole { until: Some(until) } if u64::from(until) > at => {
                    at = u64::from(until);
                }
                Mapping::Hole { .. } => break,
            }
        }
        Ok(runs)
    }

    /// Gives back what `runs` reserved from logical block `block` on,
    /// when a file is cut before its data was written: the runs past the
    /// cut leave the list and one that straddles it is shortened.
    pub fn unplace_from(&mut self, runs: &mut Vec<Run>, block: u32) {
        let mut kept = Vec::with_capacity(runs.len());
        for mut run in runs.drain(..) {
            if !run.new || run.block + run.len <= block {
                kept.push(run);
            } else if run.block >= block {
                self.unplace(&[run]);
            } else {
                // The shortened run still holds its block back.
                let keep = block - run.block;
                self.unreserve(run.physical + u64::from(keep), u64::from(run.len - keep));
                run.len = keep;
                kept.push(run);
            }
        }
        *runs = kept;
    }

    /// Gives back the reserved blocks of `runs` that were not passed to
    /// [`Fs::written`].
    pub fn unplace(&mut self, runs: &[Run]) {
        for run in runs.iter().filter(|run| run.new) {
            self.unreserve(run.physical, u64::from(run.len));
            self.held = self.held.saturating_sub(1);
        }
    }

    /// Records that the data of `runs` is on the device: the new ones
    /// become part of file `ino`, which grows to `size` if that is larger,
    /// and the file is stamped with the time. All of it or, on an error,
    /// none: the caller then still owns the reserved blocks.
    ///
    /// `NoSpace` is not expected: every run from [`Fs::place`] holds back
    /// the block its extent may need. It can still happen in a tree deep
    /// enough to split at several levels at once on a disk with nothing
    /// else free, and the caller must then report the data as not written.
    ///
    /// Growing must not uncover stale bytes: if the old size was inside a
    /// block that the file has, the caller has written that whole block,
    /// with zeros (or data) after the old end, and had called
    /// [`Fs::settle_cut`] before writing it.
    ///
    /// `last` is the block that holds the file's last byte at the new
    /// size, as it was written. With it, a file that grows inside a block
    /// it already had costs one flush of the device and not two: the
    /// transaction carries the bytes the file grew by, so it does not
    /// matter whether they reached their place before a crash.
    pub fn written(
        &mut self,
        ino: u32,
        runs: &[Run],
        size: u64,
        now_ns: u64,
        last: Option<&[u8]>,
    ) -> Result<(), FsError> {
        let new = runs.iter().filter(|run| run.new).count() as u64;
        // What these runs held back is theirs to use now, and must be
        // there before the first of them changes anything.
        let others = self.held.saturating_sub(new);
        if self.alloc.free() < HEADROOM + others + new {
            return Err(FsError::NoSpace);
        }
        self.change(|fs| {
            let mut inode = fs.iget(ino)?;
            if inode.kind() != S_IFREG || size > FILE_MAX {
                return Err(FsError::Invalid);
            }
            let held = fs.held;
            fs.held = others;
            for (mapped, run) in runs.iter().filter(|run| run.new).enumerate() {
                if let Err(e) = fs.map_inode(ino, &mut inode, run.block, run.physical, run.len) {
                    if mapped > 0 {
                        // Half made in memory: nothing more is written.
                        fs.failed = true;
                    }
                    fs.held = held;
                    return Err(e);
                }
            }
            let tail = fs.tail_of(ino, &inode, runs, size, last)?;
            // Whatever the transaction carried of this file is out of
            // date: the block has been written again.
            fs.drop_tail_quietly(ino, tail.is_some());
            if size > inode.size {
                inode.size = size;
                match tail {
                    Some(run) => fs.tails.push(Tail { ino, run }),
                    // The bytes the new size uncovers were written in
                    // place.
                    None => fs.txn_data = true,
                }
            }
            inode.mtime = now_ns;
            inode.ctime = now_ns;
            fs.iput(ino, &inode)?;
            fs.held += fs.promised.return_spare(ino, new);
            Ok(())
        })
    }

    /// The bytes that growing file `ino` to `size` adds, if the
    /// transaction can carry them: they are inside one block, which the
    /// file had before these `runs`, and the caller gave that block.
    fn tail_of(
        &mut self,
        ino: u32,
        inode: &Inode,
        runs: &[Run],
        size: u64,
        last: Option<&[u8]>,
    ) -> Result<Option<DataRun>, FsError> {
        let Some(last) = last.filter(|last| last.len() == BLOCK) else {
            return Ok(None);
        };
        let block = BLOCK as u64;
        if size <= inode.size
            || inode.size.is_multiple_of(block)
            || inode.size / block != (size - 1) / block
            || self.txn_data
            || self.cut.contains(&ino)
            || self.cut_committing.contains(&ino)
        {
            return Ok(None);
        }
        let index = (inode.size / block) as u32;
        if runs
            .iter()
            .any(|run| run.new && run.block <= index && index - run.block < run.len)
        {
            return Ok(None);
        }
        let root = self.extent_root(inode)?;
        let Mapping::Mapped { physical, .. } = self.tree_lookup(&root, ino, index)? else {
            return Ok(None);
        };
        // What an earlier write-back in this transaction added to the
        // same block is carried again, as the block now has it.
        let mut at = (inode.size % block) as usize;
        if let Some(tail) = self.tails.iter().find(|tail| tail.ino == ino) {
            if tail.run.block != physical {
                return Ok(None);
            }
            at = at.min(tail.run.at);
        }
        let end = (size - u64::from(index) * block) as usize;
        Ok(Some(DataRun {
            block: physical,
            at,
            bytes: last[at..end].to_vec(),
        }))
    }

    /// Forgets what the running transaction carried of file `ino`. With
    /// `replaced` something newer takes its place; without, the data is
    /// flushed before the transaction instead.
    fn drop_tail_quietly(&mut self, ino: u32, replaced: bool) {
        if replaced {
            self.tails.retain(|tail| tail.ino != ino);
        } else {
            self.drop_tail(ino);
        }
    }

    /// Says that blocks of file data are about to be written in place:
    /// each with its device block and what will be written. To be called
    /// before every such write that [`Fs::written`] does not follow at
    /// once with the same blocks, and before those too.
    ///
    /// A crash puts back the bytes the journal's last transaction
    /// carries. That is what makes them safe, and it is wrong once the
    /// application writes others over them: the old bytes would come
    /// back over the new, a sector neither old nor new. So before bytes
    /// that differ go there, a transaction that carries nothing is made
    /// durable after that one. `Busy` while a commit is being written.
    pub fn before_write<'a>(
        &mut self,
        ino: u32,
        blocks: impl Iterator<Item = (u64, &'a [u8])>,
    ) -> Result<(), FsError> {
        if self.tail_last.is_empty() && self.tails.is_empty() {
            return Ok(());
        }
        let mut retire = false;
        let mut stale = false;
        for (physical, data) in blocks {
            let differs = |run: &DataRun| {
                run.block == physical
                    && data.get(run.at..run.at + run.bytes.len()) != Some(&run.bytes[..])
            };
            retire |= self.tail_last.iter().any(differs);
            stale |= self
                .tails
                .iter()
                .any(|tail| tail.ino == ino && differs(&tail.run));
        }
        if stale {
            self.drop_tail(ino);
        }
        if retire {
            self.retire_tails()?;
        }
        Ok(())
    }

    /// Makes a pending cut of file `ino` durable, so that its last block
    /// can be written in place: see [`Fs::cut_pending`]. `Busy` while a
    /// commit is being written.
    pub fn settle_cut(&mut self, ino: u32) -> Result<(), FsError> {
        self.settle(ino)
    }

    /// Tells the file system that data was written in place which the
    /// next transaction depends on (zeros over the old end of a file that
    /// is about to grow).
    pub fn data_written(&mut self) {
        self.txn_data = true;
    }

    /// Changes a file's size and times without touching its blocks: what
    /// the kernel calls after writing over blocks the file already has.
    /// Growing must not uncover stale bytes: the caller has zeroed, on
    /// disk, the part of the last block that was past the old size.
    pub fn set_size(&mut self, ino: u32, size: u64, now_ns: u64) -> Result<(), FsError> {
        self.change(|fs| {
            let inode = fs.iget(ino)?;
            if inode.kind() != S_IFREG || size > FILE_MAX || size < inode.size {
                return Err(FsError::Invalid);
            }
            // The bytes the new size uncovers were written in place.
            fs.txn_data |= size > inode.size;
            fs.update(ino, |inode| {
                inode.size = size;
                inode.mtime = now_ns;
                inode.ctime = now_ns;
            })
        })
    }

    /// Makes a pending cut of file `ino` durable before its last block is
    /// written again.
    ///
    /// Shrinking a file to a size inside a block leaves that block in
    /// place, with the bytes past the new size still on disk. Writing
    /// there (new data, or the zeros that growing the file needs) changes
    /// the block in place, at once. If the machine died before the
    /// transaction with the smaller size was durable, the file would come
    /// back at its old size with those bytes replaced. So the cut is
    /// committed first.
    fn settle(&mut self, ino: u32) -> Result<(), FsError> {
        if self.cut_committing.contains(&ino) {
            return Err(FsError::Busy);
        }
        if self.cut.contains(&ino) {
            if self.committing {
                return Err(FsError::Busy);
            }
            self.commit()?;
        }
        Ok(())
    }

    /// Whether file `ino` has a cut that is not durable yet, so that its
    /// last block must not be written in place: the kernel asks before it
    /// writes that block back, and commits first if so.
    pub fn cut_pending(&self, ino: u32) -> bool {
        self.cut.contains(&ino) || self.cut_committing.contains(&ino)
    }

    /// Zeros, on disk, what follows the end of the file in its last block,
    /// so that growing the file shows zeros there and not what an earlier
    /// truncation left.
    fn zero_tail(&mut self, ino: u32, inode: &Inode) -> Result<(), FsError> {
        let used = (inode.size % BLOCK as u64) as usize;
        if used == 0 {
            return Ok(());
        }
        let root = self.extent_root(inode)?;
        let Mapping::Mapped { physical, .. } =
            self.tree_lookup(&root, ino, (inode.size / BLOCK as u64) as u32)?
        else {
            return Ok(());
        };
        let mut block = vec![0u8; BLOCK];
        read_block(&*self.dev, physical, &mut block)?;
        if block[used..].iter().any(|b| *b != 0) {
            block[used..].fill(0);
            write_blocks(&*self.dev, physical, &block)?;
            self.txn_data = true;
        }
        Ok(())
    }

    /// Sets the size of a file. Shrinking frees the blocks past the new
    /// size; growing leaves a hole that reads as zeros.
    pub fn truncate(&mut self, ino: u32, size: u64, now_ns: u64) -> Result<(), FsError> {
        self.change(|fs| {
            let mut inode = fs.iget(ino)?;
            match inode.kind() {
                S_IFREG => {}
                S_IFDIR => return Err(FsError::IsDir),
                _ => return Err(FsError::Invalid),
            }
            if size > FILE_MAX {
                return Err(FsError::TooLarge);
            }
            if size < inode.size {
                let keep = size.div_ceil(BLOCK as u64);
                if keep <= FILE_BLOCKS_MAX {
                    let mut root = fs.extent_root(&inode)?;
                    let freed = fs.tree_truncate(&mut root, ino, keep as u32, false)?;
                    inode.body = root.encode_root();
                    inode.blocks = inode.blocks.saturating_sub(freed);
                }
                if !size.is_multiple_of(BLOCK as u64) {
                    fs.cut.insert(ino);
                }
            } else if size > inode.size {
                fs.settle(ino)?;
                fs.zero_tail(ino, &inode)?;
            }
            inode.size = size;
            inode.mtime = now_ns;
            inode.ctime = now_ns;
            fs.iput(ino, &inode)
        })
    }

    fn read_data(
        &mut self,
        ino: u32,
        inode: &Inode,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, FsError> {
        if offset >= inode.size {
            return Ok(0);
        }
        let len = buf.len().min((inode.size - offset) as usize);
        let root = self.extent_root(inode)?;
        let mut scratch = vec![0u8; BLOCK];
        let mut done = 0;
        while done < len {
            let pos = offset + done as u64;
            let block = (pos / BLOCK as u64) as u32;
            let within = (pos % BLOCK as u64) as usize;
            let rest = len - done;
            match self.tree_lookup(&root, ino, block)? {
                Mapping::Mapped { physical, len: run } => {
                    if within == 0 && rest >= BLOCK {
                        let blocks = (rest / BLOCK).min(run as usize).min(256);
                        self.dev.read(
                            physical * BLOCK_SECTORS,
                            &mut buf[done..done + blocks * BLOCK],
                        )?;
                        for i in 0..blocks {
                            if let Some(data) = self.patched.get(&(physical + i as u64)) {
                                buf[done + i * BLOCK..done + (i + 1) * BLOCK].copy_from_slice(data);
                            }
                        }
                        done += blocks * BLOCK;
                    } else {
                        let n = rest.min(BLOCK - within);
                        match self.patched.get(&physical) {
                            Some(data) => scratch.copy_from_slice(data),
                            None => read_block(&*self.dev, physical, &mut scratch)?,
                        }
                        buf[done..done + n].copy_from_slice(&scratch[within..within + n]);
                        done += n;
                    }
                }
                Mapping::Hole { until } => {
                    let hole_end = until.map_or(u64::MAX, |u| u64::from(u) * BLOCK as u64);
                    let n = rest.min((hole_end - pos).min(usize::MAX as u64) as usize);
                    buf[done..done + n].fill(0);
                    done += n;
                }
            }
        }
        Ok(len)
    }

    /// Reads from a file straight from the device. Returns the bytes read,
    /// fewer than asked at the end of the file.
    pub fn read(&mut self, ino: u32, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let inode = self.iget(ino)?;
        match inode.kind() {
            S_IFREG => self.read_data(ino, &inode, offset, buf),
            S_IFDIR => Err(FsError::IsDir),
            _ => Err(FsError::Invalid),
        }
    }

    fn write_data(
        &mut self,
        ino: u32,
        offset: u64,
        data: &[u8],
        now_ns: u64,
    ) -> Result<(), FsError> {
        let mut inode = self.iget(ino)?;
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|end| *end <= FILE_MAX)
            .ok_or(FsError::TooLarge)?;
        if data.is_empty() {
            return Ok(());
        }
        self.need_headroom()?;
        if end > inode.size {
            self.settle(ino)?;
            self.zero_tail(ino, &inode)?;
        }
        let mut scratch = vec![0u8; BLOCK];
        let mut done = 0;
        let mut outcome = Ok(());
        while done < data.len() {
            let step = (|| -> Result<usize, FsError> {
                let pos = offset + done as u64;
                let block = (pos / BLOCK as u64) as u32;
                let within = (pos % BLOCK as u64) as usize;
                let rest = data.len() - done;
                let root = self.extent_root(&inode)?;
                match self.tree_lookup(&root, ino, block)? {
                    Mapping::Mapped { physical, len: run } => {
                        if within == 0 && rest >= BLOCK {
                            let blocks = (rest / BLOCK).min(run as usize).min(256);
                            write_blocks(&*self.dev, physical, &data[done..done + blocks * BLOCK])?;
                            Ok(blocks * BLOCK)
                        } else {
                            let n = rest.min(BLOCK - within);
                            read_block(&*self.dev, physical, &mut scratch)?;
                            scratch[within..within + n].copy_from_slice(&data[done..done + n]);
                            write_blocks(&*self.dev, physical, &scratch)?;
                            Ok(n)
                        }
                    }
                    Mapping::Hole { until } => {
                        let hole = until.map_or(u64::MAX, |u| u64::from(u - block));
                        let want = ((within + rest).div_ceil(BLOCK) as u64).min(hole).min(256);
                        let goal = self.tree_goal(&root, ino)?;
                        let (physical, got) = self.reserve(goal, want)?;
                        let n = rest.min(got as usize * BLOCK - within);
                        let mut fresh = vec![0u8; got as usize * BLOCK];
                        fresh[within..within + n].copy_from_slice(&data[done..done + n]);
                        let written = write_blocks(&*self.dev, physical, &fresh)
                            .map_err(FsError::from)
                            .and_then(|()| {
                                self.map_inode(ino, &mut inode, block, physical, got as u32)
                            });
                        if let Err(e) = written {
                            self.unreserve(physical, got);
                            return Err(e);
                        }
                        Ok(n)
                    }
                }
            })();
            match step {
                Ok(n) => done += n,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        // Whatever was written before a failure is part of the file: its
        // blocks are mapped, and the inode must say so.
        let end = offset + done as u64;
        if end > inode.size {
            inode.size = end;
            // The new size uncovers bytes that were written in place: the
            // transaction that carries it must not be found after a crash
            // without them.
            self.txn_data = true;
        }
        inode.mtime = now_ns;
        inode.ctime = now_ns;
        self.iput(ino, &inode)?;
        outcome
    }

    /// Writes to a file straight to the device, allocating what it needs.
    /// The data is durable after the next [`Fs::sync`].
    pub fn write(
        &mut self,
        ino: u32,
        offset: u64,
        data: &[u8],
        now_ns: u64,
    ) -> Result<(), FsError> {
        // This writes in place whatever a transaction may carry.
        if !self.tails.is_empty() {
            self.tails.clear();
            self.txn_data = true;
        }
        self.retire_tails()?;
        self.change(|fs| {
            let inode = fs.iget(ino)?;
            match inode.kind() {
                S_IFREG => fs.write_data(ino, offset, data, now_ns),
                S_IFDIR => Err(FsError::IsDir),
                _ => Err(FsError::Invalid),
            }
        })
    }
}

//! Files on a disk: a Burrow volume mounted in the kernel.
//!
//! The file system itself is `jk_core::burrow`, the code the host tools
//! and the crash bench run. This module gives it a disk, a lock, the time,
//! and the shape the rest of the kernel expects: paths, open files, errors
//! as Linux numbers them.
//!
//! Names and attributes go through the volume's lock to the file
//! system, which keeps its metadata in memory. The contents of files go
//! through the page cache (`super::cache`).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::Ordering;

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFDIR, S_IFLNK, S_IFREG, Stat};
use jk_core::burrow::format::Inode;
use jk_core::burrow::{Fs, FsError, SetAttr};
use jk_hal::addr::PhysAddr;
use jk_hal::sync::{Once, SpinLock};

use super::File;
use super::cache::{self, Shared};
use crate::dev::blk::Disk;
use crate::sync::{Mutex, MutexGuard};
use crate::uaccess::UserIo;
use crate::{klog, time};

/// The root directory's inode.
pub const ROOT: u32 = 2;
/// Longest name of one entry.
pub const NAME_MAX: usize = 255;
/// Symbolic links followed while resolving one path.
const LINKS_MAX: usize = 40;

/// The error Linux reports for a file system error.
pub fn errno(e: FsError) -> Errno {
    match e {
        FsError::NotFound => Errno::ENOENT,
        FsError::Exists => Errno::EEXIST,
        FsError::NotDir => Errno::ENOTDIR,
        FsError::IsDir => Errno::EISDIR,
        FsError::NotEmpty => Errno::ENOTEMPTY,
        FsError::NoSpace => Errno::ENOSPC,
        FsError::NameTooLong => Errno::ENAMETOOLONG,
        FsError::Invalid => Errno::EINVAL,
        FsError::TooLarge => Errno::EFBIG,
        FsError::TooManyLinks => Errno::EMLINK,
        FsError::ReadOnly => Errno::EROFS,
        FsError::Busy => Errno::EBUSY,
        FsError::Io(_) => Errno::EIO,
        FsError::Corrupt(what) => {
            klog!("file system: {what}");
            Errno::EIO
        }
    }
}

/// A mounted volume.
pub struct Volume {
    pub(super) fs: Mutex<Fs>,
    /// The disk under the file system: the page cache reads and writes
    /// the contents of files there itself.
    pub(super) disk: Arc<Disk>,
    /// The files the kernel knows something of, by inode: the ones in
    /// use, and the ones with pages in the cache.
    nodes: SpinLock<BTreeMap<u32, Entry>>,
    /// Files that lost their last name with nobody using them, whose
    /// pages and blocks wait to be let go.
    doomed: SpinLock<Vec<Arc<Shared>>>,
    /// The disk is read-only and its journal changes blocks of data:
    /// see [`Volume::overlay`].
    patched: bool,
    /// What `stat` reports as the device.
    pub dev: u64,
}

struct Entry {
    /// Dead while nothing uses the file.
    node: Weak<Node>,
    shared: Arc<Shared>,
}

/// A file or directory in use: open, mapped, or a working directory.
pub struct Node {
    pub vol: Arc<Volume>,
    pub ino: u32,
    /// The type bits of its mode.
    pub kind: u32,
    /// Its pages, its size, and whether its last name is gone: then its
    /// blocks are freed when this is dropped.
    pub shared: Arc<Shared>,
}

impl Drop for Node {
    fn drop(&mut self) {
        // The pages of a file that still has a name stay for whoever
        // opens it next.
        if self.shared.removed.load(Ordering::Acquire) {
            cache::discard(&self.vol, &self.shared);
            if let Err(e) = self.vol.fs.lock().release(self.ino) {
                // The next mount finishes the removal.
                klog!("file system: releasing inode {}: {e:?}", self.ino);
            }
            self.vol.forget(&self.shared, true);
        }
    }
}

/// What a path leads to.
pub struct Found {
    /// The directory that holds, or would hold, the last name.
    pub parent: u32,
    /// The last name; empty when the path ends at the root, `.` or `..`.
    pub name: Vec<u8>,
    /// The inode and type of what is there, if anything.
    pub entry: Option<(u32, u32)>,
}

/// The volume's file system, locked. Dropping it must not drop the last
/// reference to a [`Node`] of the same volume: that takes the lock again.
pub struct Locked<'a> {
    vol: &'a Arc<Volume>,
    pub fs: Held<'a>,
}

/// The lock of [`Locked`], which gives it back before the rest of
/// `Locked` is dropped.
pub struct Held<'a>(Option<MutexGuard<'a, Fs>>);

impl Deref for Held<'_> {
    type Target = Fs;
    fn deref(&self) -> &Fs {
        self.0.as_deref().expect("held until dropped")
    }
}

impl DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Fs {
        self.0.as_deref_mut().expect("held until dropped")
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // Files removed under the lock are let go without it: their
        // caches are locked before the file system, never after.
        self.fs.0 = None;
        self.vol.reap();
    }
}

impl Volume {
    /// Mounts the Burrow file system on `disk`.
    pub fn mount(disk: Arc<Disk>, id: u64) -> Result<Arc<Volume>, FsError> {
        let fs = Fs::mount(disk.clone())?;
        Ok(Arc::new(Volume {
            patched: fs.has_patched(),
            fs: Mutex::new(fs),
            disk,
            nodes: SpinLock::new(BTreeMap::new()),
            doomed: SpinLock::new(Vec::new()),
            dev: id,
        }))
    }

    pub fn lock(self: &Arc<Self>) -> Locked<'_> {
        Locked {
            vol: self,
            fs: Held(Some(self.fs.lock())),
        }
    }

    /// Puts over pages just read what the journal says they hold. Only
    /// a read-only disk needs it: on any other, mounting wrote the
    /// journal's blocks in their places.
    pub(super) fn overlay(&self, pages: &[(u64, PhysAddr)]) {
        if !self.patched {
            return;
        }
        let fs = self.fs.lock();
        for (block, frame) in pages {
            if let Some(data) = fs.patched(*block) {
                jk_hal::frame::write(*frame, 0, data);
            }
        }
    }

    /// Every file the volume knows something of.
    pub(super) fn files(&self) -> Vec<Arc<Shared>> {
        self.nodes
            .lock()
            .values()
            .map(|entry| entry.shared.clone())
            .collect()
    }

    /// Stops remembering a file: always if it is `gone`, and otherwise
    /// only if nothing uses it.
    pub(super) fn forget(&self, shared: &Arc<Shared>, gone: bool) {
        let mut nodes = self.nodes.lock();
        if nodes.get(&shared.ino).is_some_and(|entry| {
            Arc::ptr_eq(&entry.shared, shared) && (gone || entry.node.strong_count() == 0)
        }) {
            nodes.remove(&shared.ino);
        }
    }

    /// Lets go of the files that were removed with nobody using them.
    pub(super) fn reap(&self) {
        loop {
            let Some(shared) = self.doomed.lock().pop() else {
                return;
            };
            cache::discard(self, &shared);
            if let Err(e) = self.fs.lock().release(shared.ino) {
                klog!("file system: releasing inode {}: {e:?}", shared.ino);
            }
            self.forget(&shared, true);
        }
    }

    /// Makes everything written so far durable.
    pub fn sync(&self) -> Result<(), Errno> {
        cache::flush_all(self, true);
        self.fs.lock().sync().map_err(errno)
    }

    /// Syncs and leaves the journal empty: the last thing before power off.
    pub fn settle(&self) {
        if self.fs.lock().is_read_only() {
            return;
        }
        cache::flush_all(self, true);
        let mut fs = self.fs.lock();
        if let Err(e) = fs.sync().and_then(|()| fs.checkpoint()) {
            klog!("file system: the last sync failed: {e:?}");
        }
        let [reads, writes, flushes] = self.disk.counts();
        klog!("disk: {reads} reads, {writes} writes, {flushes} flushes");
        let cache = cache::usage();
        klog!(
            "page cache: {} pages held, {} read, {} written, {} given back",
            cache.pages,
            cache.read,
            cache.written,
            cache.evicted
        );
    }
}

impl Locked<'_> {
    /// The node of inode `ino`, shared with whoever else uses the file.
    pub fn node(&self, ino: u32, kind: u32) -> Arc<Node> {
        let mut nodes = self.vol.nodes.lock();
        let shared = match nodes.get(&ino) {
            Some(entry) => {
                if let Some(node) = entry.node.upgrade() {
                    return node;
                }
                entry.shared.clone()
            }
            None => Arc::new(Shared::new(ino)),
        };
        let node = Arc::new(Node {
            vol: self.vol.clone(),
            ino,
            kind,
            shared: shared.clone(),
        });
        nodes.insert(
            ino,
            Entry {
                node: Arc::downgrade(&node),
                shared,
            },
        );
        node
    }

    /// An inode lost its last name: free it now, or when the last user of
    /// the file lets go.
    pub fn orphaned(&mut self, ino: u32) -> Result<(), Errno> {
        // The flag is set through the table, not through the node: taking
        // a reference to the node here could make this thread the one that
        // drops the last, with the volume locked. A node whose count is
        // already zero is being dropped or was long ago: it has looked at
        // the flag or will find it clear, so the file is freed from here,
        // once the lock is given back, pages and all.
        let nodes = self.vol.nodes.lock();
        match nodes.get(&ino) {
            Some(entry) if entry.node.strong_count() > 0 => {
                entry.shared.removed.store(true, Ordering::Release);
                Ok(())
            }
            Some(entry) => {
                self.vol.doomed.lock().push(entry.shared.clone());
                Ok(())
            }
            None => {
                drop(nodes);
                self.fs.release(ino).map_err(errno)
            }
        }
    }

    /// What `stat` reports as the device of the volume's files.
    pub fn dev(&self) -> u64 {
        self.vol.dev
    }

    /// Follows `path` from directory `start`. `follow` says whether a
    /// symbolic link in the last position is followed.
    pub fn walk(&mut self, start: u32, path: &[u8], follow: bool) -> Result<Found, Errno> {
        if path.is_empty() {
            return Err(Errno::ENOENT);
        }
        let mut dir = if path[0] == b'/' { ROOT } else { start };
        // A trailing slash means the path names a directory.
        let mut must_be_dir = path.ends_with(b"/");
        let mut pending: VecDeque<Vec<u8>> = path
            .split(|b| *b == b'/')
            .filter(|c| !c.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        let mut links = 0;
        // What the walk stands on: the directory `dir`, reached as `name`
        // in `parent`.
        let mut found = Found {
            parent: ROOT,
            name: Vec::new(),
            entry: Some((dir, S_IFDIR)),
        };
        if dir != ROOT {
            found.parent = self.fs.parent(dir).map_err(errno)?;
        }
        while let Some(name) = pending.pop_front() {
            let last = pending.is_empty();
            if name.len() > NAME_MAX {
                return Err(Errno::ENAMETOOLONG);
            }
            if name == b"." {
                continue;
            }
            if name == b".." {
                dir = self.fs.parent(dir).map_err(errno)?;
                let parent = self.fs.parent(dir).map_err(errno)?;
                found = Found {
                    parent,
                    name: Vec::new(),
                    entry: Some((dir, S_IFDIR)),
                };
                continue;
            }
            let Some((ino, dtype)) = self.fs.lookup(dir, &name).map_err(errno)? else {
                // Only the last name may be missing.
                return if last {
                    Ok(Found {
                        parent: dir,
                        name,
                        entry: None,
                    })
                } else {
                    Err(Errno::ENOENT)
                };
            };
            let kind = u32::from(dtype) << 12;
            if kind == S_IFLNK && (!last || follow || must_be_dir) {
                links += 1;
                if links > LINKS_MAX {
                    return Err(Errno::ELOOP);
                }
                let target = self.fs.readlink(ino).map_err(errno)?;
                if target.is_empty() {
                    return Err(Errno::ENOENT);
                }
                if target[0] == b'/' {
                    dir = ROOT;
                    found = Found {
                        parent: ROOT,
                        name: Vec::new(),
                        entry: Some((ROOT, S_IFDIR)),
                    };
                }
                must_be_dir |= last && target.ends_with(b"/");
                for part in target.rsplit(|b| *b == b'/').filter(|c| !c.is_empty()) {
                    pending.push_front(part.to_vec());
                }
                continue;
            }
            if !last && kind != S_IFDIR {
                return Err(Errno::ENOTDIR);
            }
            found = Found {
                parent: dir,
                name,
                entry: Some((ino, kind)),
            };
            if kind == S_IFDIR {
                dir = ino;
            }
        }
        if must_be_dir && found.entry.is_some_and(|(_, kind)| kind != S_IFDIR) {
            return Err(Errno::ENOTDIR);
        }
        Ok(found)
    }

    /// Changes attributes of an inode.
    pub fn set_attr(&mut self, ino: u32, attr: &SetAttr) -> Result<(), Errno> {
        self.fs
            .setattr(ino, attr, time::realtime_ns())
            .map_err(errno)?;
        // A time the application chose replaces the time of a write
        // that is still in the cache.
        if let (Some(mtime), Some(entry)) = (attr.mtime, self.vol.nodes.lock().get(&ino)) {
            if entry.shared.mtime_hint().is_some() {
                entry.shared.set_mtime(mtime);
            }
        }
        Ok(())
    }

    pub fn stat(&mut self, ino: u32) -> Result<Stat, Errno> {
        let inode = self.fs.getattr(ino).map_err(errno)?;
        let mut stat = stat_of(self.vol.dev, ino, &inode);
        // A file with writes in the cache is larger and newer than its
        // inode says.
        if let Some(entry) = self.vol.nodes.lock().get(&ino) {
            if let Some(size) = entry.shared.size_hint() {
                stat.size = size;
            }
            if let Some(mtime) = entry.shared.mtime_hint() {
                stat.mtime = mtime;
                stat.ctime = stat.ctime.max(mtime);
            }
        }
        Ok(stat)
    }
}

fn stat_of(dev: u64, ino: u32, inode: &Inode) -> Stat {
    Stat {
        dev,
        ino: u64::from(ino),
        mode: u32::from(inode.mode),
        nlink: inode.nlink,
        uid: inode.uid,
        gid: inode.gid,
        rdev: u64::from(inode.rdev),
        size: inode.size,
        blksize: 4096,
        blocks: inode.blocks * 8,
        atime: inode.atime,
        mtime: inode.mtime,
        ctime: inode.ctime,
    }
}

/// An open file or directory of a volume.
pub struct DiskFile {
    pub node: Arc<Node>,
}

impl DiskFile {
    /// The entries of the directory from `cookie` on, at most `max`.
    pub fn entries(
        &self,
        cookie: u64,
        max: usize,
    ) -> Result<Vec<jk_core::burrow::DirEntry>, Errno> {
        if self.node.kind != S_IFDIR {
            return Err(Errno::ENOTDIR);
        }
        self.node
            .vol
            .lock()
            .fs
            .readdir(self.node.ino, cookie, max)
            .map_err(errno)
    }

    pub fn truncate(&self, size: u64) -> Result<(), Errno> {
        self.node.truncate(size)
    }

    pub fn set_attr(&self, attr: &SetAttr) -> Result<(), Errno> {
        self.node.vol.lock().set_attr(self.node.ino, attr)
    }
}

impl Node {
    /// Marks the file as the program that runs: from now on it cannot be
    /// opened for writing or change size.
    pub fn set_text(&self) {
        self.shared.text.store(true, Ordering::Release);
    }

    /// Makes what was written to the file durable: its pages, and then
    /// everything the file system has pending, because the names that
    /// lead to the file are part of it.
    pub fn sync(&self, data_only: bool) -> Result<(), Errno> {
        let flushed = if self.kind == S_IFREG {
            cache::flush(&self.vol, &self.shared, data_only)
        } else {
            Ok(false)
        };
        if flushed != Ok(true) {
            self.vol.fs.lock().sync().map_err(errno)?;
        }
        flushed.map(|_| ())
    }

    /// Whether the file is the program that runs.
    pub fn is_text(&self) -> bool {
        self.shared.text.load(Ordering::Acquire)
    }

    /// Sets the size of the file.
    pub fn truncate(&self, size: u64) -> Result<(), Errno> {
        if self.kind != S_IFREG {
            return Err(Errno::EINVAL);
        }
        if self.is_text() {
            return Err(Errno::ETXTBSY);
        }
        cache::truncate(&self.vol, &self.shared, size)
    }

    /// The page at `offset` of the file, for a mapping of it.
    pub fn frame(&self, offset: u64, want: cache::Want) -> Result<cache::Mapped, Errno> {
        cache::frame(&self.vol, &self.shared, offset, want)
    }

    /// Reads into kernel memory from `offset`. Returns the bytes read,
    /// fewer than asked at the end of the file.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        if self.kind != S_IFREG {
            return Err(Errno::EINVAL);
        }
        cache::read_bytes(&self.vol, &self.shared, offset, buf)
    }
}

impl File for DiskFile {
    fn seekable(&self) -> bool {
        true
    }

    fn size(&self) -> Result<u64, Errno> {
        if self.node.kind != S_IFREG {
            return Ok(0);
        }
        cache::size(&self.node.vol, &self.node.shared)
    }

    fn read_at(&self, io: &mut UserIo, offset: u64) -> Result<usize, Errno> {
        if self.node.kind == S_IFDIR {
            return Err(Errno::EISDIR);
        }
        if self.node.kind != S_IFREG {
            return Err(Errno::EINVAL);
        }
        cache::read_user(&self.node.vol, &self.node.shared, io, offset)
    }

    fn write_at(&self, io: &mut UserIo, offset: Option<u64>) -> Result<(usize, u64), Errno> {
        if self.node.kind != S_IFREG {
            return Err(Errno::EINVAL);
        }
        cache::write(&self.node.vol, &self.node.shared, io, offset)
    }

    fn sync(&self, data_only: bool) -> Result<(), Errno> {
        self.node.sync(data_only)
    }

    fn stat(&self) -> Stat {
        // A file that is open has an inode; if the disk fails, what is
        // known without it is still reported.
        self.node.vol.lock().stat(self.node.ino).unwrap_or(Stat {
            dev: self.node.vol.dev,
            ino: u64::from(self.node.ino),
            mode: self.node.kind,
            ..Stat::default()
        })
    }

    fn node(&self) -> Option<&Arc<Node>> {
        Some(&self.node)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The volume mounted at `/`.
static ROOT_VOLUME: Once<Arc<Volume>> = Once::new();

pub fn root() -> Option<&'static Arc<Volume>> {
    ROOT_VOLUME.get()
}

/// The root directory's node, if there is a root volume.
pub fn root_node() -> Option<Arc<Node>> {
    root().map(|vol| vol.lock().node(ROOT, S_IFDIR))
}

/// Mounts the first disk as `/` if it holds a file system, and starts the
/// thread that writes the cache back and commits changes periodically.
/// Called from a thread: it reads the disk.
pub fn mount_root() {
    let Some(disk) = crate::dev::disks().first() else {
        return;
    };
    if !Fs::probe(&**disk) {
        klog!("disk 0 holds no file system: there are no files");
        return;
    }
    let read_only = disk.is_read_only();
    match Volume::mount(disk.clone(), 0x800) {
        Ok(vol) => {
            let stats = vol.fs.lock().stats();
            klog!(
                "/ is disk 0{}: {} MiB, {} MiB free",
                if read_only { " (read-only)" } else { "" },
                stats.blocks >> 8,
                stats.free_blocks >> 8
            );
            cache::start(ROOT_VOLUME.call_once(|| vol), read_only);
        }
        Err(e) => klog!("disk 0 cannot be mounted: {e:?}"),
    }
}

/// The last thing before the machine stops: everything written is made
/// durable.
pub fn settle() {
    if let Some(vol) = root() {
        vol.settle();
    }
}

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
use core::sync::atomic::{AtomicBool, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFDIR, S_IFLNK, S_IFREG, Stat};
use jk_core::burrow::format::Inode;
use jk_core::burrow::{Fs, FsError, SetAttr};
use jk_core::manifest::{self, Manifest};
use jk_hal::addr::PhysAddr;
use jk_hal::sync::{Once, SpinLock};

use super::cache::{self, Shared};
use super::share::{self, Share};
use super::{File, inotify};
use crate::dev::blk::Disk;
use crate::dev::p9::Channel;
use crate::sync::{Mutex, MutexGuard};
use crate::uaccess::UserIo;
use crate::{klog, report, time};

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
    /// Nothing is written to the disk.
    pub read_only: bool,
    /// The directory of another volume this one is mounted on. The root
    /// volume has none.
    on: Once<(Arc<Volume>, u32)>,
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

/// A directory to walk from: in a volume, or in a folder of the host.
#[derive(Clone)]
pub enum Tree {
    Disk(Arc<Volume>, u32),
    Share(Arc<Share>, share::Names),
}

/// Where a walk ended.
pub enum Walked {
    /// In this volume.
    Found(Found),
    /// At the edge of the volume: the walk goes on from `to` with `rest`
    /// of the path, which is relative.
    Cross { to: Tree, rest: Vec<u8> },
}

/// Where a path ends: in a volume, which is locked, or in a folder of
/// the host.
pub enum Target<'a, 'b> {
    Disk(&'a mut Locked<'b>, Found),
    Share(share::Pos),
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
            read_only: fs.is_read_only(),
            on: Once::new(),
            fs: Mutex::new(fs),
            disk,
            nodes: SpinLock::new(BTreeMap::new()),
            doomed: SpinLock::new(Vec::new()),
            dev: id,
        }))
    }

    /// The volume and directory this one is mounted on; `None` for the
    /// root volume.
    pub fn mounted_on(&self) -> Option<(Arc<Volume>, u32)> {
        self.on.get().cloned()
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
            report!(crate::log::ERR, "file system: the last sync failed: {e:?}");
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
    /// Inode `ino` as `inotify` watches it.
    pub fn key(&self, ino: u32) -> super::inotify::Key {
        (Arc::as_ptr(self.vol) as usize, ino)
    }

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

    /// The volume that is locked.
    pub fn volume(&self) -> &Arc<Volume> {
        self.vol
    }

    /// Follows `path` from directory `start`, as far as this volume goes.
    /// `follow` says whether a symbolic link in the last position is
    /// followed. A path that starts with `/` starts at the root of this
    /// volume: whoever calls gives such a path to the root volume.
    pub fn walk(&mut self, start: u32, path: &[u8], follow: bool) -> Result<Walked, Errno> {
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
                if dir == ROOT
                    && let Some((vol, covered)) = self.vol.on.get()
                {
                    // Out of this volume: `..` of the directory it
                    // is mounted on.
                    pending.push_front(name);
                    return Ok(Walked::Cross {
                        to: Tree::Disk(vol.clone(), *covered),
                        rest: rest_of(&pending, must_be_dir),
                    });
                }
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
                    Ok(Walked::Found(Found {
                        parent: dir,
                        name,
                        entry: None,
                    }))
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
                must_be_dir |= last && target.ends_with(b"/");
                if target[0] == b'/' && self.vol.on.get().is_some() {
                    // The root a link names is the root of everything,
                    // not of the volume the link is in.
                    for part in target.rsplit(|b| *b == b'/').filter(|c| !c.is_empty()) {
                        pending.push_front(part.to_vec());
                    }
                    return Ok(Walked::Cross {
                        to: Tree::Disk(root().ok_or(Errno::ENOENT)?.clone(), ROOT),
                        rest: rest_of(&pending, must_be_dir),
                    });
                }
                if target[0] == b'/' {
                    dir = ROOT;
                    found = Found {
                        parent: ROOT,
                        name: Vec::new(),
                        entry: Some((ROOT, S_IFDIR)),
                    };
                }
                for part in target.rsplit(|b| *b == b'/').filter(|c| !c.is_empty()) {
                    pending.push_front(part.to_vec());
                }
                continue;
            }
            if !last && kind != S_IFDIR {
                return Err(Errno::ENOTDIR);
            }
            if kind == S_IFDIR
                && let Some(to) = mounted_on(self.vol.dev, ino)
            {
                // Something is mounted on this directory: what the
                // name leads to is the root of that.
                return Ok(Walked::Cross {
                    to,
                    rest: rest_of(&pending, must_be_dir),
                });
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
        Ok(Walked::Found(found))
    }

    /// [`Locked::walk`] for a path that must stay in this volume.
    pub fn walk_here(&mut self, start: u32, path: &[u8], follow: bool) -> Result<Found, Errno> {
        match self.walk(start, path, follow)? {
            Walked::Found(found) => Ok(found),
            Walked::Cross { .. } => Err(Errno::EXDEV),
        }
    }

    /// The file a path led to, which is in use from now on.
    pub fn found_node(&self, found: &Found, ino: u32, kind: u32) -> Arc<Node> {
        let node = self.node(ino, kind);
        node.shared.set_place(found.parent, &found.name);
        node
    }

    /// The file `ino` went from one directory and name to another.
    pub fn moved(&self, ino: u32, from: &Found, to: &Found) {
        if let Some(entry) = self.vol.nodes.lock().get(&ino)
            && entry
                .shared
                .place()
                .is_some_and(|(dir, name)| dir == from.parent && name == from.name)
        {
            entry.shared.set_place(to.parent, &to.name);
        }
    }

    /// Changes attributes of an inode. The caller tells who watches it.
    pub fn set_attr(&mut self, ino: u32, attr: &SetAttr) -> Result<(), Errno> {
        self.fs
            .setattr(ino, attr, time::realtime_ns())
            .map_err(errno)?;
        // A time the application chose replaces the time of a write
        // that is still in the cache.
        if let (Some(mtime), Some(entry)) = (attr.mtime, self.vol.nodes.lock().get(&ino))
            && entry.shared.mtime_hint().is_some()
        {
            entry.shared.set_mtime(mtime);
        }
        Ok(())
    }

    pub fn stat(&mut self, ino: u32) -> Result<Stat, Errno> {
        let inode = self.fs.getattr(ino).map_err(errno)?;
        let mut stat = stat_of(self.vol.dev, ino, &inode);
        stat.blocks += self.fs.promised(ino) * 8;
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

/// What is left of a walk, as a relative path.
fn rest_of(pending: &VecDeque<Vec<u8>>, must_be_dir: bool) -> Vec<u8> {
    let mut rest = Vec::new();
    for name in pending {
        rest.extend_from_slice(name);
        rest.push(b'/');
    }
    if rest.is_empty() {
        rest.push(b'.');
    } else if !must_be_dir {
        rest.pop();
    }
    rest
}

/// The most volumes a path passes through: a link in one volume that
/// names a link in another could otherwise send a walk round for ever.
const CROSSINGS_MAX: usize = 40;

/// Follows `path` from `start` through every volume and folder it leads
/// into, and hands where it ends to `f`.
pub fn resolve<T>(
    start: Tree,
    path: &[u8],
    follow: bool,
    f: impl FnOnce(Target) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let mut at = start;
    let mut path = path.to_vec();
    for _ in 0..CROSSINGS_MAX {
        (at, path) = match at {
            Tree::Disk(vol, start) => {
                let mut locked = vol.lock();
                match locked.walk(start, &path, follow)? {
                    Walked::Found(found) => return f(Target::Disk(&mut locked, found)),
                    Walked::Cross { to, rest } => (to, rest),
                }
            }
            Tree::Share(share, dir) => match share.resolve(&dir, &path, follow)? {
                share::Walked::Found(pos) => return f(Target::Share(pos)),
                share::Walked::Cross { to, rest } => (to, rest),
            },
        };
    }
    Err(Errno::ELOOP)
}

/// Where `path` ends, as a directory to walk from and a path that from
/// there leads to the same place without leaving the volume or folder.
/// For a call that names two paths and needs both in one place.
pub fn locate(start: Tree, path: &[u8], follow: bool) -> Result<(Tree, Vec<u8>), Errno> {
    let mut at = start;
    let mut path = path.to_vec();
    for _ in 0..CROSSINGS_MAX {
        let crossed = match &at {
            Tree::Disk(vol, start) => match vol.lock().walk(*start, &path, follow)? {
                Walked::Found(_) => None,
                Walked::Cross { to, rest } => Some((to, rest)),
            },
            Tree::Share(share, dir) => match share.resolve(dir, &path, follow)? {
                share::Walked::Found(_) => None,
                share::Walked::Cross { to, rest } => Some((to, rest)),
            },
        };
        match crossed {
            None => return Ok((at, path)),
            Some(next) => (at, path) = next,
        }
    }
    Err(Errno::ELOOP)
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

    /// `fallocate`: the file reaches `end`, with space set aside from
    /// `offset` to there.
    pub fn allocate(&self, offset: u64, end: u64) -> Result<(), Errno> {
        let node = &self.node;
        if node.kind != S_IFREG {
            return Err(Errno::ENODEV);
        }
        if node.is_text() {
            return Err(Errno::ETXTBSY);
        }
        cache::set_aside(&node.vol, &node.shared, offset, end)?;
        if end > cache::size(&node.vol, &node.shared)? {
            node.truncate(end)?;
        }
        Ok(())
    }

    pub fn set_attr(&self, attr: &SetAttr) -> Result<(), Errno> {
        self.node.vol.lock().set_attr(self.node.ino, attr)?;
        self.node.tell(inotify::IN_ATTRIB);
        Ok(())
    }
}

impl Node {
    /// The file as `inotify` watches it.
    pub fn key(&self) -> super::inotify::Key {
        (Arc::as_ptr(&self.vol) as usize, self.ino)
    }

    /// Tells who watches the file, and the directory it is in, that
    /// `what` happened to it.
    pub fn tell(&self, what: u32) {
        if !inotify::active() {
            return;
        }
        let what = if self.kind == S_IFDIR {
            what | inotify::IN_ISDIR
        } else {
            what
        };
        if let Some((parent, name)) = self.shared.place() {
            let unlinked = self.shared.removed.load(Ordering::Acquire);
            let parent = (Arc::as_ptr(&self.vol) as usize, parent);
            inotify::tell_parent(parent, what, &name, unlinked);
        }
        inotify::tell(self.key(), what, 0, &[]);
    }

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
        cache::truncate(&self.vol, &self.shared, size)?;
        self.tell(inotify::IN_MODIFY);
        Ok(())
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
        let read = cache::read_user(&self.node.vol, &self.node.shared, io, offset)?;
        if read > 0 {
            self.node.tell(inotify::IN_ACCESS);
        }
        Ok(read)
    }

    fn write_at(&self, io: &mut UserIo, offset: Option<u64>) -> Result<(usize, u64), Errno> {
        if self.node.kind != S_IFREG {
            return Err(Errno::EINVAL);
        }
        let wrote = cache::write(&self.node.vol, &self.node.shared, io, offset)?;
        if wrote.0 > 0 {
            self.node.tell(inotify::IN_MODIFY);
        }
        Ok(wrote)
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
/// Every mounted volume, the root first.
static VOLUMES: SpinLock<Vec<Arc<Volume>>> = SpinLock::new(Vec::new());
/// The directories that have something mounted on them, by device and
/// inode, and the root of what is mounted.
static COVERED: SpinLock<Vec<(u64, u32, Tree)>> = SpinLock::new(Vec::new());
/// Whether `COVERED` holds anything: a walk asks at every directory.
static ANY_COVERED: AtomicBool = AtomicBool::new(false);

pub fn root() -> Option<&'static Arc<Volume>> {
    ROOT_VOLUME.get()
}

/// Every mounted volume, the root first.
pub fn volumes() -> Vec<Arc<Volume>> {
    VOLUMES.lock().clone()
}

/// The root of what is mounted on directory `ino` of the volume `dev`,
/// if anything is.
fn mounted_on(dev: u64, ino: u32) -> Option<Tree> {
    if !ANY_COVERED.load(Ordering::Acquire) {
        return None;
    }
    COVERED
        .lock()
        .iter()
        .find(|(d, i, _)| *d == dev && *i == ino)
        .map(|(_, _, to)| to.clone())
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
            VOLUMES.lock().push(ROOT_VOLUME.call_once(|| vol).clone());
            cache::start();
        }
        Err(e) => report!(crate::log::ERR, "disk 0 cannot be mounted: {e:?}"),
    }
}

/// The manifest of the image the root disk holds: what it runs and how.
/// `None` for a disk without one, and without a disk.
pub fn root_manifest() -> Result<Option<Manifest>, manifest::LoadError> {
    match crate::dev::disks().first() {
        Some(disk) if root().is_some() => manifest::load(&**disk),
        _ => Ok(None),
    }
}

/// The directory a path from the root leads to, as a place to work in.
pub fn working_directory(path: &str) -> Result<crate::process::Cwd, Errno> {
    let root = root().ok_or(Errno::ENOENT)?;
    resolve(
        Tree::Disk(root.clone(), ROOT),
        path.as_bytes(),
        true,
        |target| match target {
            Target::Disk(vol, found) => match found.entry {
                Some((ino, S_IFDIR)) => Ok(crate::process::Cwd::Disk(vol.node(ino, S_IFDIR))),
                Some(_) => Err(Errno::ENOTDIR),
                None => Err(Errno::ENOENT),
            },
            Target::Share(pos) => match pos.kind() {
                Some(S_IFDIR) => Ok(crate::process::Cwd::Share(pos.share.clone(), pos.names())),
                Some(_) => Err(Errno::ENOTDIR),
                None => Err(Errno::ENOENT),
            },
        },
    )
}

/// Why a volume the host asked for is not mounted.
#[derive(Debug)]
pub enum MountError {
    /// No disk in that slot, or none whose file system has that label.
    NoDisk,
    /// The disk holds no file system this kernel reads.
    NoFileSystem,
    /// The disk is the root's, or mounted already.
    InUse,
    /// The file system would not mount.
    Fs(FsError),
    /// The place to mount it on cannot be reached or made.
    Path(Errno),
    /// The host's server of a folder does not answer as it must.
    Host(Errno),
}

/// The directory `path` names, made with every directory above it that
/// is missing, as Docker does for the target of a volume: an image need
/// not know where its volumes will go. What is made is made in the
/// volume the path passes through, which for a VM is its own copy of the
/// root.
fn directory(path: &str) -> Result<(Arc<Volume>, u32), Errno> {
    let root = root().ok_or(Errno::ENOENT)?;
    if !path.starts_with('/') {
        return Err(Errno::EINVAL);
    }
    let mut at = (root.clone(), ROOT);
    for name in path.split('/').filter(|name| !name.is_empty()) {
        let (vol, dir) = at;
        at = resolve(Tree::Disk(vol, dir), name.as_bytes(), true, |target| {
            // Nothing is mounted inside a folder of the host: what
            // would be covered is the host's directory, which this
            // kernel has no name for.
            let Target::Disk(locked, found) = target else {
                return Err(Errno::EXDEV);
            };
            match found.entry {
                Some((ino, S_IFDIR)) => Ok((locked.vol.clone(), ino)),
                Some(_) => Err(Errno::ENOTDIR),
                None => {
                    let ino = locked
                        .fs
                        .create(
                            found.parent,
                            &found.name,
                            (S_IFDIR | 0o755) as u16,
                            0,
                            0,
                            0,
                            time::realtime_ns(),
                        )
                        .map_err(errno)?;
                    Ok((locked.vol.clone(), ino))
                }
            }
        })?;
    }
    Ok(at)
}

/// Mounts the volume on `disk` at `path`, which is made if it is not
/// there. `index` tells its files from those of other volumes in `stat`.
pub fn mount_at(disk: &Arc<Disk>, index: usize, path: &str) -> Result<(), MountError> {
    if VOLUMES
        .lock()
        .iter()
        .any(|vol| Arc::ptr_eq(&vol.disk, disk))
    {
        return Err(MountError::InUse);
    }
    if !Fs::probe(&**disk) {
        return Err(MountError::NoFileSystem);
    }
    let vol = Volume::mount(disk.clone(), 0x800 + 16 * index as u64).map_err(MountError::Fs)?;
    let (parent, ino) = mount_point(path).map_err(MountError::Path)?;
    vol.on.call_once(|| (parent.clone(), ino));
    let stats = vol.fs.lock().stats();
    klog!(
        "{path} is disk {index}{}: {} MiB, {} MiB free",
        if vol.read_only { " (read-only)" } else { "" },
        stats.blocks >> 8,
        stats.free_blocks >> 8
    );
    VOLUMES.lock().push(vol.clone());
    cover(&parent, ino, Tree::Disk(vol, ROOT));
    Ok(())
}

/// The directory to mount on at `path`, made if it is not there. `/`
/// itself is the root disk's.
fn mount_point(path: &str) -> Result<(Arc<Volume>, u32), Errno> {
    let (parent, ino) = directory(path)?;
    if ino == ROOT && parent.on.get().is_none() {
        return Err(Errno::EBUSY);
    }
    Ok((parent, ino))
}

fn cover(parent: &Arc<Volume>, ino: u32, with: Tree) {
    COVERED.lock().push((parent.dev, ino, with));
    ANY_COVERED.store(true, Ordering::Release);
}

/// The folders of the host that are mounted, and where.
static SHARES: SpinLock<Vec<(Arc<Share>, alloc::string::String)>> = SpinLock::new(Vec::new());

/// Mounts the folder of the host behind `channel` at `path`, which is
/// made if it is not there.
pub fn mount_share(channel: &Arc<Channel>, index: usize, path: &str) -> Result<(), MountError> {
    if SHARES
        .lock()
        .iter()
        .any(|(share, _)| share.tag() == channel.tag())
    {
        return Err(MountError::InUse);
    }
    let share = Share::attach(channel.clone(), 0xa00 + index as u64).map_err(MountError::Host)?;
    let (parent, ino) = mount_point(path).map_err(MountError::Path)?;
    share.set_mounted_on(parent.clone(), ino);
    klog!("{path} is the folder {:?} of the host", share.tag());
    SHARES.lock().push((share.clone(), path.into()));
    cover(&parent, ino, Tree::Share(share, Vec::new()));
    Ok(())
}

/// Where the folder `share` is mounted.
pub fn share_path(share: &Arc<Share>) -> Option<alloc::string::String> {
    SHARES
        .lock()
        .iter()
        .find(|(known, _)| Arc::ptr_eq(known, share))
        .map(|(_, path)| path.clone())
}

/// The label of the file system on `disk`, if it holds one.
pub fn label(disk: &Arc<Disk>) -> Option<alloc::string::String> {
    let label = Fs::label(&**disk)?;
    let end = label.iter().position(|b| *b == 0).unwrap_or(label.len());
    core::str::from_utf8(&label[..end]).ok().map(Into::into)
}

/// The last thing before the machine stops: everything written is made
/// durable.
pub fn settle() {
    for vol in volumes() {
        vol.settle();
    }
}

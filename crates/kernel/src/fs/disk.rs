//! Files on a disk: a Burrow volume mounted in the kernel.
//!
//! The file system itself is `jk_core::burrow`, the code the host tools
//! and the crash bench run. This module gives it a disk, a lock, the time,
//! and the shape the rest of the kernel expects: paths, open files, errors
//! as Linux numbers them.
//!
//! Every operation runs under the volume's lock, straight against the
//! disk. That is correct and slow; the page cache that makes it fast
//! replaces the data path without changing what is promised here.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFDIR, S_IFLNK, S_IFREG, Stat};
use jk_core::block::BlockDevice;
use jk_core::burrow::format::Inode;
use jk_core::burrow::{Fs, FsError, SetAttr};
use jk_hal::sync::{Once, SpinLock};

use super::File;
use crate::sync::{Mutex, MutexGuard};
use crate::uaccess::UserIo;
use crate::{klog, sched, time};

/// The root directory's inode.
pub const ROOT: u32 = 2;
/// Longest name of one entry.
pub const NAME_MAX: usize = 255;
/// Symbolic links followed while resolving one path.
const LINKS_MAX: usize = 40;
/// The piece a read or write moves at a time.
const CHUNK: usize = 256 * 1024;
/// How often changes nobody synced are made durable.
const COMMIT_INTERVAL_NS: u64 = 5_000_000_000;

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
    fs: Mutex<Fs>,
    /// The files something holds open or stands in, by inode.
    nodes: SpinLock<BTreeMap<u32, (Weak<Node>, Arc<AtomicBool>)>>,
    /// What `stat` reports as the device.
    pub dev: u64,
}

/// A file or directory in use: open, mapped, or a working directory.
pub struct Node {
    pub vol: Arc<Volume>,
    pub ino: u32,
    /// The type bits of its mode.
    pub kind: u32,
    /// Its last name is gone: its blocks are freed when this is dropped.
    removed: Arc<AtomicBool>,
}

impl Drop for Node {
    fn drop(&mut self) {
        {
            let mut nodes = self.vol.nodes.lock();
            if nodes
                .get(&self.ino)
                .is_some_and(|(n, _)| n.strong_count() == 0)
            {
                nodes.remove(&self.ino);
            }
        }
        if self.removed.load(Ordering::Acquire) {
            if let Err(e) = self.vol.fs.lock().release(self.ino) {
                // The next mount finishes the removal.
                klog!("file system: releasing inode {}: {e:?}", self.ino);
            }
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
    pub fs: MutexGuard<'a, Fs>,
}

impl Volume {
    /// Mounts the Burrow file system on `dev`.
    pub fn mount(dev: Arc<dyn BlockDevice>, id: u64) -> Result<Arc<Volume>, FsError> {
        let fs = Fs::mount(dev)?;
        Ok(Arc::new(Volume {
            fs: Mutex::new(fs),
            nodes: SpinLock::new(BTreeMap::new()),
            dev: id,
        }))
    }

    pub fn lock(self: &Arc<Self>) -> Locked<'_> {
        Locked {
            vol: self,
            fs: self.fs.lock(),
        }
    }

    /// Makes what has been written durable.
    pub fn sync(&self) -> Result<(), Errno> {
        self.fs.lock().sync().map_err(errno)
    }

    /// Syncs and leaves the journal empty: the last thing before power off.
    pub fn settle(&self) {
        let mut fs = self.fs.lock();
        if fs.is_read_only() {
            return;
        }
        if let Err(e) = fs.sync().and_then(|()| fs.checkpoint()) {
            klog!("file system: the last sync failed: {e:?}");
        }
    }
}

impl Locked<'_> {
    /// The node of inode `ino`, shared with whoever else uses the file.
    pub fn node(&self, ino: u32, kind: u32) -> Arc<Node> {
        let mut nodes = self.vol.nodes.lock();
        if let Some(node) = nodes.get(&ino).and_then(|(n, _)| n.upgrade()) {
            return node;
        }
        let removed = Arc::new(AtomicBool::new(false));
        let node = Arc::new(Node {
            vol: self.vol.clone(),
            ino,
            kind,
            removed: removed.clone(),
        });
        nodes.insert(ino, (Arc::downgrade(&node), removed));
        node
    }

    /// An inode lost its last name: free it now, or when the last user of
    /// the file lets go.
    pub fn orphaned(&mut self, ino: u32) -> Result<(), Errno> {
        // The flag is set through the table, not through the node: taking
        // a reference to the node here could make this thread the one that
        // drops the last, with the volume locked. A node whose count is
        // already zero is being dropped: it has not looked at the flag yet
        // and will find it clear, so this thread frees the inode.
        let in_use = {
            let nodes = self.vol.nodes.lock();
            match nodes.get(&ino) {
                Some((node, removed)) if node.strong_count() > 0 => {
                    removed.store(true, Ordering::Release);
                    true
                }
                _ => false,
            }
        };
        if in_use {
            Ok(())
        } else {
            self.fs.release(ino).map_err(errno)
        }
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

    pub fn stat(&mut self, ino: u32) -> Result<Stat, Errno> {
        let inode = self.fs.getattr(ino).map_err(errno)?;
        Ok(stat_of(self.vol.dev, ino, &inode))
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
        if self.node.kind != S_IFREG {
            return Err(Errno::EINVAL);
        }
        self.node
            .vol
            .lock()
            .fs
            .truncate(self.node.ino, size, time::realtime_ns())
            .map_err(errno)
    }

    pub fn set_attr(&self, attr: &SetAttr) -> Result<(), Errno> {
        self.node
            .vol
            .lock()
            .fs
            .setattr(self.node.ino, attr, time::realtime_ns())
            .map_err(errno)
    }
}

impl File for DiskFile {
    fn seekable(&self) -> bool {
        true
    }

    fn size(&self) -> Result<u64, Errno> {
        Ok(self
            .node
            .vol
            .lock()
            .fs
            .getattr(self.node.ino)
            .map_err(errno)?
            .size)
    }

    fn read_at(&self, io: &mut UserIo, mut offset: u64) -> Result<usize, Errno> {
        if self.node.kind == S_IFDIR {
            return Err(Errno::EISDIR);
        }
        let mut buf = vec![0u8; io.remaining().min(CHUNK)];
        while io.remaining() > 0 {
            let want = io.remaining().min(buf.len());
            let got = self
                .node
                .vol
                .lock()
                .fs
                .read(self.node.ino, offset, &mut buf[..want])
                .map_err(errno);
            match got.and_then(|n| io.put(&buf[..n])) {
                Ok(0) => break,
                Ok(n) => offset += n as u64,
                // What was read before the error is the call's result.
                Err(e) if io.done() == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(io.done())
    }

    fn write_at(&self, io: &mut UserIo, offset: Option<u64>) -> Result<(usize, u64), Errno> {
        if self.node.kind != S_IFREG {
            return Err(Errno::EINVAL);
        }
        let mut buf = vec![0u8; io.remaining().min(CHUNK)];
        let mut at = offset;
        let mut end = offset.unwrap_or(0);
        loop {
            let moved = io.take(&mut buf).and_then(|n| {
                if n == 0 {
                    return Ok(0);
                }
                let mut vol = self.node.vol.lock();
                // Appending means "at the end, whatever it is by now": the
                // size is read under the lock the write is made under.
                let offset = match at {
                    Some(offset) => offset,
                    None => vol.fs.getattr(self.node.ino).map_err(errno)?.size,
                };
                vol.fs
                    .write(self.node.ino, offset, &buf[..n], time::realtime_ns())
                    .map_err(errno)?;
                end = offset + n as u64;
                at = at.map(|_| end);
                Ok(n)
            });
            match moved {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if io.done() == 0 => return Err(e),
                Err(_) => break,
            }
            if io.remaining() == 0 {
                break;
            }
        }
        Ok((io.done(), end))
    }

    fn sync(&self) -> Result<(), Errno> {
        self.node.vol.sync()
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
/// thread that commits changes periodically. Called from a thread: it
/// reads the disk.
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
            ROOT_VOLUME.call_once(|| vol);
            if !read_only {
                let started = sched::spawn(
                    sched::Spawn {
                        name: "commit",
                        process: None,
                        tls: None,
                        inherit: false,
                    },
                    commit_loop,
                );
                if started.is_none() {
                    klog!("no memory for the commit thread: only fsync makes changes durable");
                }
            }
        }
        Err(e) => klog!("disk 0 cannot be mounted: {e:?}"),
    }
}

/// Makes changes durable every few seconds, so that what an application
/// never syncs is lost only if the machine dies soon after.
fn commit_loop() {
    let vol = root().expect("started after the root volume is mounted");
    loop {
        sched::wait::sleep_until(jk_hal::time::now_ns() + COMMIT_INTERVAL_NS, false);
        let mut fs = vol.fs.lock();
        if fs.dirty() {
            if let Err(e) = fs.commit_at(time::realtime_ns()) {
                klog!("file system: commit failed: {e:?}; nothing more is written");
                return;
            }
        }
    }
}

/// The last thing before the machine stops: everything written is made
/// durable.
pub fn settle() {
    if let Some(vol) = root() {
        vol.settle();
    }
}

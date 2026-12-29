//! A folder of the host, mounted over 9p.
//!
//! Nothing of it is kept here: every read, write and lookup asks the
//! host, so what the host changes shows at once and what the program
//! writes is the host's file the moment the call returns. The price is a
//! visit to the host per call; a volume is the place for data that must
//! be fast.
//!
//! A place in the folder is the names that lead to it from the folder's
//! root. A fid, the server's handle for a place, is made when something
//! is asked of the place and let go after, except for an open file,
//! which keeps one. The server never follows a symbolic link: a walk
//! here reads the link and goes on by itself, inside the guest's view of
//! things, so a link that names `/etc` means the guest's `/etc`.
//!
//! What the host answers is input (`jk_core::p9`): an answer that breaks
//! the protocol is an I/O error for the call that got it.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Stat};
use jk_core::p9::{self, Attr, DirEntry, Qid, Reply, SetAttr, Statfs};
use jk_hal::sync::{Once, SpinLock};

use super::File;
use super::disk::{NAME_MAX, ROOT, Tree, Volume};
use crate::dev::p9::{Channel, MSIZE};
use crate::klog;
use crate::uaccess::UserIo;

/// The names from the folder's root to a place in it.
pub type Names = Vec<Vec<u8>>;

/// Symbolic links followed while resolving one path.
const LINKS_MAX: usize = 40;
/// The fid of the folder's root.
const ROOT_FID: u32 = 0;
/// One request is out at a time, so one tag does.
const TAG: u16 = 1;

/// The open flags that mean the same on every architecture and to the
/// server: how the file is opened, and `O_CREAT`, `O_EXCL`, `O_TRUNC`
/// and `O_APPEND`.
const OPEN_FLAGS: u32 = 0o3 | 0o100 | 0o200 | 0o1000 | 0o2000;

pub struct Share {
    channel: Arc<Channel>,
    /// The largest message the server takes, no more than the driver's.
    msize: usize,
    next_fid: AtomicU32,
    /// Fids given back, to use again.
    free: SpinLock<Vec<u32>>,
    /// What `stat` reports as the device.
    pub dev: u64,
    /// The directory of a volume this folder is mounted on.
    on: Once<(Arc<Volume>, u32)>,
}

/// A handle of the server's for a place, given back when dropped. Not to
/// be dropped with a spin lock held: giving it back asks the host.
pub struct Fid {
    share: Arc<Share>,
    id: u32,
}

impl Drop for Fid {
    fn drop(&mut self) {
        // Whatever the answer, the server has forgotten the fid.
        let _ = self
            .share
            .ask(p9::clunk(TAG, self.id), &[], |r| r.nothing());
        self.share.free.lock().push(self.id);
    }
}

/// Where a walk in a folder ended.
pub enum Walked {
    Found(Pos),
    /// Out of the folder: the walk goes on at `to` with `rest`.
    Cross {
        to: Tree,
        rest: Vec<u8>,
    },
}

/// What a path in a folder leads to.
pub struct Pos {
    pub share: Arc<Share>,
    /// The directory that holds, or would hold, the last name.
    pub dir: Names,
    /// The last name; empty when the path ends at a directory reached by
    /// `.` or `..`, or at the folder's root.
    pub name: Vec<u8>,
    /// What is there, if anything.
    pub entry: Option<Qid>,
}

impl Pos {
    /// The names from the folder's root to what the path names.
    pub fn names(&self) -> Names {
        let mut names = self.dir.clone();
        if !self.name.is_empty() {
            names.push(self.name.clone());
        }
        names
    }

    /// The type bits of what is there.
    pub fn kind(&self) -> Option<u32> {
        self.entry.map(kind_of)
    }
}

fn kind_of(qid: Qid) -> u32 {
    if qid.is_dir() {
        S_IFDIR
    } else if qid.is_symlink() {
        S_IFLNK
    } else {
        S_IFREG
    }
}

fn errno(e: p9::Error) -> Errno {
    match e {
        // A number Linux has, as the contract says the server answers.
        p9::Error::Host(n @ 1..=4095) => Errno(n as i32),
        p9::Error::Host(_) | p9::Error::Malformed => Errno::EIO,
    }
}

impl Share {
    /// Starts a session with the server behind `channel` and attaches to
    /// the folder.
    pub fn attach(channel: Arc<Channel>, dev: u64) -> Result<Arc<Share>, Errno> {
        let mut share = Share {
            channel,
            msize: MSIZE,
            next_fid: AtomicU32::new(ROOT_FID + 1),
            free: SpinLock::new(Vec::new()),
            dev,
            on: Once::new(),
        };
        let (msize, speaks) = share.ask(p9::version(MSIZE as u32), &[], |r| r.version())?;
        // A server that speaks something else, or whose messages are too
        // small to carry a name and a little data, is not one to use.
        if !speaks || (msize as usize) < 4096 {
            return Err(Errno::EPROTONOSUPPORT);
        }
        share.msize = (msize as usize).min(MSIZE);
        share.ask(p9::attach(TAG, ROOT_FID), &[], |r| r.one_qid())?;
        Ok(Arc::new(share))
    }

    pub fn tag(&self) -> &str {
        self.channel.tag()
    }

    /// Says where the folder is mounted: once, by whoever mounts it.
    pub fn set_mounted_on(&self, vol: Arc<Volume>, ino: u32) {
        self.on.call_once(|| (vol, ino));
    }

    pub fn mounted_on(&self) -> Option<(Arc<Volume>, u32)> {
        self.on.get().cloned()
    }

    /// Sends a request and reads its answer with `parse`.
    fn ask<T>(
        &self,
        request: Vec<u8>,
        data: &[u8],
        parse: impl FnOnce(Reply) -> Result<T, p9::Error>,
    ) -> Result<T, Errno> {
        let (kind, tag) = p9::expects(&request).ok_or(Errno::EIO)?;
        let answer = self.channel.call(&request, data).map_err(|_| Errno::EIO)?;
        Reply::of(&answer, kind, tag).and_then(parse).map_err(|e| {
            if e == p9::Error::Malformed {
                klog!(
                    "9p {}: an answer of the host breaks the protocol",
                    self.tag()
                );
            }
            errno(e)
        })
    }

    fn new_fid(&self) -> u32 {
        if let Some(id) = self.free.lock().pop() {
            return id;
        }
        self.next_fid.fetch_add(1, Ordering::Relaxed)
    }

    /// Walks from the folder's root through `names`. Returns the qid of
    /// every name that was there and, if all were, a fid for where the
    /// walk ended. The server does not follow links: a qid that is a
    /// link's ends what can be believed of the ones after it.
    fn walk(self: &Arc<Self>, names: &[Vec<u8>]) -> Result<(Option<Fid>, Vec<Qid>), Errno> {
        let fid = Fid {
            share: self.clone(),
            id: self.new_fid(),
        };
        let mut qids = Vec::with_capacity(names.len());
        let mut from = ROOT_FID;
        let mut chunks = names.chunks(p9::WALK_MAX).peekable();
        if chunks.peek().is_none() {
            // Another name for the root.
            self.ask(p9::walk(TAG, ROOT_FID, fid.id, &[]), &[], |r| r.walk())?;
            return Ok((Some(fid), qids));
        }
        for chunk in chunks {
            let refs: Vec<&[u8]> = chunk.iter().map(Vec::as_slice).collect();
            let got = match self.ask(p9::walk(TAG, from, fid.id, &refs), &[], |r| r.walk()) {
                Ok(got) => got,
                Err(e) => {
                    if from == ROOT_FID {
                        // The fid was never made: nothing to give back
                        // to the server, only the number.
                        self.free.lock().push(fid.id);
                        core::mem::forget(fid);
                    }
                    // The first name of the chunk is not there.
                    return if e == Errno::ENOENT {
                        Ok((None, qids))
                    } else {
                        Err(e)
                    };
                }
            };
            let complete = got.len() == chunk.len();
            qids.extend(got);
            if !complete {
                if from == ROOT_FID {
                    self.free.lock().push(fid.id);
                    core::mem::forget(fid);
                }
                return Ok((None, qids));
            }
            from = fid.id;
        }
        Ok((Some(fid), qids))
    }

    /// A fid for the place `names` lead to, which must be there.
    pub fn fid(self: &Arc<Self>, names: &[Vec<u8>]) -> Result<Fid, Errno> {
        let (fid, qids) = self.walk(names)?;
        match fid {
            Some(fid) => Ok(fid),
            // What stopped the walk: a name that is not there, or one
            // that is there and is not a directory.
            None if qids.len() + 1 < names.len() && qids.last().is_some_and(|q| !q.is_dir()) => {
                Err(Errno::ENOTDIR)
            }
            None => Err(Errno::ENOENT),
        }
    }

    /// Follows `path`, which is relative, from the directory `dir`.
    /// `follow` says whether a link in the last position is followed.
    pub fn resolve(
        self: &Arc<Self>,
        dir: &[Vec<u8>],
        path: &[u8],
        follow: bool,
    ) -> Result<Walked, Errno> {
        if path.is_empty() {
            return Err(Errno::ENOENT);
        }
        let mut must_be_dir = path.ends_with(b"/");
        let mut pending: VecDeque<Vec<u8>> = path
            .split(|b| *b == b'/')
            .filter(|c| !c.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        let mut stack: Names = dir.to_vec();
        let mut links = 0;
        let rest_of = |pending: &VecDeque<Vec<u8>>, must_be_dir: bool| {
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
        };
        while let Some(name) = pending.pop_front() {
            let last = pending.is_empty();
            if name.len() > NAME_MAX {
                return Err(Errno::ENAMETOOLONG);
            }
            if name == b"." {
                continue;
            }
            if name == b".." {
                if stack.pop().is_none() {
                    // Out of the folder, by the directory it is on.
                    let (vol, covered) = self.mounted_on().ok_or(Errno::ENOENT)?;
                    pending.push_front(name);
                    return Ok(Walked::Cross {
                        to: Tree::Disk(vol, covered),
                        rest: rest_of(&pending, must_be_dir),
                    });
                }
                continue;
            }
            stack.push(name);
            let (fid, qids) = self.walk(&stack)?;
            let name = stack.pop().unwrap_or_default();
            let Some(fid) = fid else {
                // Only the last name may be missing, and only it: a
                // directory on the way that went away is an error.
                return if last && qids.len() == stack.len() {
                    Ok(Walked::Found(Pos {
                        share: self.clone(),
                        dir: stack,
                        name,
                        entry: None,
                    }))
                } else {
                    Err(Errno::ENOENT)
                };
            };
            let Some(qid) = qids.last().copied() else {
                return Err(Errno::EIO);
            };
            if qid.is_symlink() && (!last || follow || must_be_dir) {
                links += 1;
                if links > LINKS_MAX {
                    return Err(Errno::ELOOP);
                }
                let target = self.ask(p9::readlink(TAG, fid.id), &[], |r| {
                    r.readlink().map(<[u8]>::to_vec)
                })?;
                drop(fid);
                if target.is_empty() {
                    return Err(Errno::ENOENT);
                }
                must_be_dir |= last && target.ends_with(b"/");
                for part in target.rsplit(|b| *b == b'/').filter(|c| !c.is_empty()) {
                    pending.push_front(part.to_vec());
                }
                if target[0] == b'/' {
                    // The root a link names is the guest's, not the
                    // folder's and never the host's.
                    let root = super::disk::root().ok_or(Errno::ENOENT)?;
                    return Ok(Walked::Cross {
                        to: Tree::Disk(root.clone(), ROOT),
                        rest: rest_of(&pending, must_be_dir),
                    });
                }
                continue;
            }
            drop(fid);
            if !last {
                if !qid.is_dir() {
                    return Err(Errno::ENOTDIR);
                }
                stack.push(name);
                continue;
            }
            if must_be_dir && !qid.is_dir() {
                return Err(Errno::ENOTDIR);
            }
            return Ok(Walked::Found(Pos {
                share: self.clone(),
                dir: stack,
                name,
                entry: Some(qid),
            }));
        }
        // The path ended at a directory it did not name: `.`, `..`, or
        // the folder's root.
        let attr = self.getattr(&stack)?;
        Ok(Walked::Found(Pos {
            share: self.clone(),
            dir: stack,
            name: Vec::new(),
            entry: Some(attr.qid),
        }))
    }

    fn getattr_fid(&self, fid: &Fid) -> Result<Attr, Errno> {
        self.ask(p9::getattr(TAG, fid.id), &[], |r| r.getattr())
    }

    pub fn getattr(self: &Arc<Self>, names: &[Vec<u8>]) -> Result<Attr, Errno> {
        let fid = self.fid(names)?;
        self.getattr_fid(&fid)
    }

    pub fn stat(self: &Arc<Self>, names: &[Vec<u8>]) -> Result<Stat, Errno> {
        self.getattr(names).map(|attr| self.stat_of(&attr))
    }

    fn stat_of(&self, attr: &Attr) -> Stat {
        Stat {
            dev: self.dev,
            ino: attr.qid.path,
            mode: attr.mode,
            nlink: attr.nlink.min(u64::from(u32::MAX)) as u32,
            uid: attr.uid,
            gid: attr.gid,
            rdev: 0,
            size: attr.size,
            blksize: 4096,
            blocks: attr.blocks,
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
        }
    }

    pub fn setattr(self: &Arc<Self>, names: &[Vec<u8>], set: &SetAttr) -> Result<(), Errno> {
        let fid = self.fid(names)?;
        self.ask(p9::setattr(TAG, fid.id, set), &[], |r| r.nothing())
    }

    pub fn readlink(self: &Arc<Self>, names: &[Vec<u8>]) -> Result<Vec<u8>, Errno> {
        let fid = self.fid(names)?;
        self.ask(p9::readlink(TAG, fid.id), &[], |r| {
            r.readlink().map(<[u8]>::to_vec)
        })
    }

    pub fn mkdir(self: &Arc<Self>, dir: &[Vec<u8>], name: &[u8], mode: u32) -> Result<(), Errno> {
        let fid = self.fid(dir)?;
        self.ask(p9::mkdir(TAG, fid.id, name, mode), &[], |r| r.one_qid())
            .map(|_| ())
    }

    pub fn unlink(
        self: &Arc<Self>,
        dir: &[Vec<u8>],
        name: &[u8],
        directory: bool,
    ) -> Result<(), Errno> {
        let fid = self.fid(dir)?;
        let flags = if directory { p9::AT_REMOVEDIR } else { 0 };
        self.ask(p9::unlinkat(TAG, fid.id, name, flags), &[], |r| r.nothing())
    }

    pub fn rename(
        self: &Arc<Self>,
        (old_dir, old): (&[Vec<u8>], &[u8]),
        (new_dir, new): (&[Vec<u8>], &[u8]),
    ) -> Result<(), Errno> {
        let from = self.fid(old_dir)?;
        let to = self.fid(new_dir)?;
        self.ask(p9::renameat(TAG, from.id, old, to.id, new), &[], |r| {
            r.nothing()
        })
    }

    pub fn link(
        self: &Arc<Self>,
        target: &[Vec<u8>],
        dir: &[Vec<u8>],
        name: &[u8],
    ) -> Result<(), Errno> {
        let file = self.fid(target)?;
        let dir = self.fid(dir)?;
        self.ask(p9::link(TAG, dir.id, file.id, name), &[], |r| r.nothing())
    }

    pub fn symlink(
        self: &Arc<Self>,
        dir: &[Vec<u8>],
        name: &[u8],
        target: &[u8],
    ) -> Result<(), Errno> {
        let fid = self.fid(dir)?;
        self.ask(p9::symlink(TAG, fid.id, name, target), &[], |r| r.one_qid())
            .map(|_| ())
    }

    pub fn statfs(self: &Arc<Self>) -> Result<Statfs, Errno> {
        let fid = self.fid(&[])?;
        self.ask(p9::statfs(TAG, fid.id), &[], |r| r.statfs())
    }

    /// Opens what `names` lead to, with the open flags of Linux.
    pub fn open(self: &Arc<Self>, names: Names, flags: u32) -> Result<ShareFile, Errno> {
        let fid = self.fid(&names)?;
        let qid = self.ask(
            p9::lopen(TAG, fid.id, flags & OPEN_FLAGS & !0o300),
            &[],
            |r| r.opened(),
        )?;
        Ok(ShareFile {
            share: self.clone(),
            fid,
            qid,
            names,
        })
    }

    /// Makes the file `name` in `dir` and opens it.
    pub fn create(
        self: &Arc<Self>,
        mut dir: Names,
        name: &[u8],
        flags: u32,
        mode: u32,
    ) -> Result<ShareFile, Errno> {
        // The fid of the directory becomes the fid of the new file.
        let fid = self.fid(&dir)?;
        let qid = self.ask(
            p9::lcreate(TAG, fid.id, name, flags & OPEN_FLAGS, mode),
            &[],
            |r| r.opened(),
        )?;
        dir.push(name.to_vec());
        Ok(ShareFile {
            share: self.clone(),
            fid,
            qid,
            names: dir,
        })
    }

    /// The path of the place `names` lead to, from the root of all.
    pub fn path_of(&self, names: &[Vec<u8>], mount: &str) -> Vec<u8> {
        let mut path = mount.as_bytes().to_vec();
        for name in names {
            if path.last() != Some(&b'/') {
                path.push(b'/');
            }
            path.extend_from_slice(name);
        }
        path
    }
}

/// An open file or directory of a folder.
pub struct ShareFile {
    share: Arc<Share>,
    /// Open on the server.
    fid: Fid,
    qid: Qid,
    names: Names,
}

impl ShareFile {
    pub fn share(&self) -> &Arc<Share> {
        &self.share
    }

    /// The names from the folder's root to this file.
    pub fn names(&self) -> &Names {
        &self.names
    }

    /// The number the server knows the file by, the same in every open.
    pub fn number(&self) -> u64 {
        self.qid.path
    }

    pub fn is_dir(&self) -> bool {
        self.qid.is_dir()
    }

    /// The most data one message carries.
    fn unit(&self) -> usize {
        self.share.msize - p9::IO_HEADER
    }

    /// The entries of the directory from `cookie` on: what one message
    /// holds of them.
    pub fn entries(&self, cookie: u64) -> Result<Vec<DirEntry>, Errno> {
        if !self.is_dir() {
            return Err(Errno::ENOTDIR);
        }
        let count = self.unit();
        self.share.ask(
            p9::readdir(TAG, self.fid.id, cookie, count as u32),
            &[],
            |r| r.readdir(count),
        )
    }

    pub fn truncate(&self, size: u64) -> Result<(), Errno> {
        let set = SetAttr {
            valid: p9::SET_SIZE,
            size,
            ..SetAttr::default()
        };
        self.share
            .ask(p9::setattr(TAG, self.fid.id, &set), &[], |r| r.nothing())
    }

    pub fn set_attr(&self, set: &SetAttr) -> Result<(), Errno> {
        self.share
            .ask(p9::setattr(TAG, self.fid.id, set), &[], |r| r.nothing())
    }

    /// Reads into `buf` at `offset`: less than `buf` holds only at the
    /// end of the file.
    pub fn read_bytes(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        let mut done = 0;
        while done < buf.len() {
            let want = (buf.len() - done).min(self.unit());
            let got = self.share.ask(
                p9::read(TAG, self.fid.id, offset + done as u64, want as u32),
                &[],
                |r| {
                    let data = r.read(want)?;
                    buf[done..done + data.len()].copy_from_slice(data);
                    Ok(data.len())
                },
            )?;
            if got == 0 {
                break;
            }
            done += got;
        }
        Ok(done)
    }
}

impl File for ShareFile {
    fn seekable(&self) -> bool {
        true
    }

    fn size(&self) -> Result<u64, Errno> {
        if self.is_dir() {
            return Ok(0);
        }
        self.share.getattr_fid(&self.fid).map(|attr| attr.size)
    }

    fn read_at(&self, io: &mut UserIo, offset: u64) -> Result<usize, Errno> {
        if self.is_dir() {
            return Err(Errno::EISDIR);
        }
        let mut done = 0;
        while io.remaining() > 0 {
            let want = io.remaining().min(self.unit());
            let mut failed = None;
            let got = self.share.ask(
                p9::read(TAG, self.fid.id, offset + done as u64, want as u32),
                &[],
                |r| {
                    let data = r.read(want)?;
                    if let Err(e) = io.put(data) {
                        failed = Some(e);
                    }
                    Ok(data.len())
                },
            );
            match (got, failed) {
                (Ok(0), None) => break,
                (Ok(got), None) => done += got,
                // What was read before the trouble was read.
                (Err(e), _) | (_, Some(e)) if done == 0 => return Err(e),
                _ => break,
            }
        }
        Ok(done)
    }

    fn write_at(&self, io: &mut UserIo, offset: Option<u64>) -> Result<(usize, u64), Errno> {
        if self.is_dir() {
            return Err(Errno::EISDIR);
        }
        // An append asks where the end is now. Another machine writing
        // the same file of the host between the question and the write
        // is not something a guest can exclude.
        let offset = match offset {
            Some(offset) => offset,
            None => self.size()?,
        };
        let mut buf = alloc::vec![0u8; io.remaining().min(self.unit())];
        let mut done = 0;
        while io.remaining() > 0 {
            let want = io.remaining().min(buf.len());
            let result = io.take(&mut buf[..want]).and_then(|taken| {
                let at = offset + done as u64;
                let header = p9::write_header(TAG, self.fid.id, at, taken as u32);
                // The header is a request like any other, with the data
                // behind it.
                self.share
                    .ask(header.to_vec(), &buf[..taken], |r| r.written(taken))
            });
            match result {
                Ok(0) => break,
                Ok(n) => {
                    done += n;
                    if n < want {
                        // The server took less: what is left of this
                        // piece was taken from the program and not
                        // written, so the count stops here.
                        break;
                    }
                }
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok((done, offset + done as u64))
    }

    fn sync(&self, data_only: bool) -> Result<(), Errno> {
        self.share
            .ask(p9::fsync(TAG, self.fid.id, data_only), &[], |r| r.nothing())
    }

    fn stat(&self) -> Stat {
        match self.share.getattr_fid(&self.fid) {
            Ok(attr) => self.share.stat_of(&attr),
            // What is known without the host.
            Err(_) => Stat {
                dev: self.share.dev,
                ino: self.qid.path,
                mode: kind_of(self.qid),
                ..Stat::default()
            },
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The type bits of a mode.
pub fn kind_bits(mode: u32) -> u32 {
    mode & S_IFMT
}

/// What the host calls the folder, for messages.
pub fn name(share: &Share) -> String {
    share.tag().into()
}

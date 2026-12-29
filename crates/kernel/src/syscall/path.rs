//! Files by name: opening, listing, renaming, removing and describing
//! what is on the disk.

use alloc::sync::Arc;
use alloc::vec::Vec;

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFDIR, S_IFLNK, S_IFREG, S_IFSOCK, STAT_MAX, STATX_SIZE, Stat};
use jk_core::burrow::SetAttr;
use jk_core::p9;

use super::{Caller, SysResult};
use crate::fs::disk::{self, DiskFile, Found, Locked, NAME_MAX, ROOT, Target, Tree, Volume, errno};
use crate::fs::inotify;
use crate::fs::share::{self, Pos, Share, ShareFile};
use crate::fs::{self, File, O_ACCMODE, O_CLOEXEC, O_CREAT, O_EXCL, O_TRUNC, OpenFile, devices};
use crate::mm::shm;
use crate::process::Cwd;
use crate::uaccess::{self, UserIo};
use crate::{arch, time};

/// Longest path a call accepts (`PATH_MAX`, including the terminator).
const PATH_MAX: usize = 4096;

/// "Relative to the working directory", where a call takes a directory
/// descriptor.
pub const AT_FDCWD: usize = -100isize as usize;
const AT_EACCESS: usize = 0x200;
const AT_SYMLINK_NOFOLLOW: usize = 0x100;
const AT_REMOVEDIR: usize = 0x200;
const AT_SYMLINK_FOLLOW: usize = 0x400;
const AT_EMPTY_PATH: usize = 0x1000;

#[cfg(target_arch = "x86_64")]
const O_NOFOLLOW: u32 = 0o400000;
#[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
const O_NOFOLLOW: u32 = 0o100000;

fn read_path(addr: usize) -> Result<Vec<u8>, Errno> {
    uaccess::read_cstr(addr, PATH_MAX - 1)
}

/// The devices that exist whatever is on the disk.
fn device(path: &[u8]) -> Option<Arc<dyn File>> {
    if let Some(name) = shm::name_of(path)
        && let Some(file) = shm::find_named(name)
    {
        return Some(file);
    }
    match path {
        b"/dev/null" => Some(Arc::new(devices::Null)),
        b"/dev/zero" => Some(Arc::new(devices::Zero)),
        b"/dev/urandom" | b"/dev/random" => Some(Arc::new(devices::Random)),
        // The name servers are the host's to say, whatever the image
        // was built with: it does not know what network it will run in.
        b"/etc/resolv.conf" if !crate::net::dns().is_empty() => {
            let mut text = Vec::new();
            for server in crate::net::dns() {
                text.extend_from_slice(b"nameserver ");
                text.extend_from_slice(server.as_bytes());
                text.push(b'\n');
            }
            Some(Arc::new(devices::Text(text)))
        }
        // As the name servers: the machine's own names are the host's.
        // Without the file a resolver asks the name server for
        // `localhost`, and a program that looks it up at start (PostgreSQL)
        // waits for the question to time out.
        b"/etc/hosts" => Some(Arc::new(devices::Text(hosts()))),
        // CPU topology and memory summary read by allocators (tcmalloc) and
        // runtimes (MongoDB, JVM, glibc) when /sys and /proc are not mounted.
        b"/sys/devices/system/cpu/possible"
        | b"/sys/devices/system/cpu/online"
        | b"/sys/devices/system/cpu/present" => Some(Arc::new(devices::Text(cpu_range()))),
        b"/proc/cpuinfo" => Some(Arc::new(devices::Text(cpuinfo()))),
        b"/proc/stat" => Some(Arc::new(devices::Text(proc_stat()))),
        b"/proc/meminfo" => Some(Arc::new(devices::Text(meminfo()))),
        _ => None,
    }
}

fn cpu_range() -> Vec<u8> {
    let n = jk_hal::cpu::online().max(1);
    if n == 1 {
        b"0\n".to_vec()
    } else {
        alloc::format!("0-{}\n", n - 1).into_bytes()
    }
}

fn cpuinfo() -> Vec<u8> {
    let n = jk_hal::cpu::online().max(1);
    let mut text = Vec::new();
    for i in 0..n {
        if i > 0 {
            text.push(b'\n');
        }
        text.extend_from_slice(
            alloc::format!(
                "processor\t: {i}\nphysical id\t: 0\nsiblings\t: {n}\ncore id\t\t: {i}\ncpu cores\t: {n}\n"
            )
            .as_bytes(),
        );
    }
    text
}

fn proc_stat() -> Vec<u8> {
    let n = jk_hal::cpu::online().max(1);
    let mut text = b"cpu  0 0 0 0 0 0 0 0 0 0\n".to_vec();
    for i in 0..n {
        text.extend_from_slice(alloc::format!("cpu{i} 0 0 0 0 0 0 0 0 0 0\n").as_bytes());
    }
    text
}

fn meminfo() -> Vec<u8> {
    let (total, used) = crate::mm::frames::usage();
    let page = jk_hal::addr::PAGE_SIZE as u64;
    let total_kb = (total as u64 * page) / 1024;
    let free_kb = ((total - used) as u64 * page) / 1024;
    alloc::format!("MemTotal:       {total_kb:8} kB\nMemFree:        {free_kb:8} kB\nMemAvailable:   {free_kb:8} kB\n").into_bytes()
}

/// `/etc/hosts`: the loopback as `localhost`, and the machine's name at
/// its first address. No IPv6 line: the kernel has no IPv6, and a
/// program that found `::1` would try to listen there.
fn hosts() -> Vec<u8> {
    let mut text = b"127.0.0.1\tlocalhost\n".to_vec();
    let name = crate::control::hostname().unwrap_or("jerboa");
    if let Some(link) = crate::net::links().get(1) {
        let [a, b, c, d] = link.addr;
        text.extend_from_slice(alloc::format!("{a}.{b}.{c}.{d}\t{name}\n").as_bytes());
    } else {
        text.extend_from_slice(alloc::format!("127.0.1.1\t{name}\n").as_bytes());
    }
    text
}

/// The directory a path is looked up from.
fn origin(c: &Caller, dirfd: usize, path: &[u8]) -> Result<Tree, Errno> {
    let root = disk::root().ok_or(Errno::ENOENT)?;
    if path.first() == Some(&b'/') {
        return Ok(Tree::Disk(root.clone(), ROOT));
    }
    // A descriptor is an `int`: only the low 32 bits of the register count,
    // and C code may pass AT_FDCWD without sign-extending it.
    if dirfd as u32 as i32 == AT_FDCWD as i32 {
        let cwd = c.process.cwd.lock();
        return Ok(match cwd.as_ref() {
            Some(Cwd::Disk(node)) => Tree::Disk(node.vol.clone(), node.ino),
            Some(Cwd::Share(share, names)) => Tree::Share(share.clone(), names.clone()),
            None => Tree::Disk(root.clone(), ROOT),
        });
    }
    let file = c.process.files.get(dirfd)?;
    if let Some(dir) = file.file.as_any().downcast_ref::<ShareFile>() {
        if !dir.is_dir() {
            return Err(Errno::ENOTDIR);
        }
        return Ok(Tree::Share(dir.share().clone(), dir.names().clone()));
    }
    let node = file.file.node().ok_or(Errno::ENOTDIR)?;
    if node.kind != S_IFDIR {
        return Err(Errno::ENOTDIR);
    }
    Ok(Tree::Disk(node.vol.clone(), node.ino))
}

/// Looks `path` up and hands where it ends to `on_disk`, with the volume
/// locked, or to `in_share` when that is in a folder of the host.
fn with_place<T>(
    c: &Caller,
    dirfd: usize,
    path: &[u8],
    follow: bool,
    on_disk: impl FnOnce(&mut Locked, Found) -> Result<T, Errno>,
    in_share: impl FnOnce(Pos) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let start = origin(c, dirfd, path)?;
    disk::resolve(start, path, follow, |target| match target {
        Target::Disk(locked, found) => on_disk(locked, found),
        Target::Share(pos) => in_share(pos),
    })
}

/// [`with_place`] for what only a volume has: the file of a socket.
fn with_path<T>(
    c: &Caller,
    dirfd: usize,
    path: &[u8],
    follow: bool,
    f: impl FnOnce(&mut Locked, Found) -> Result<T, Errno>,
) -> Result<T, Errno> {
    with_place(c, dirfd, path, follow, f, |_| Err(Errno::EOPNOTSUPP))
}

/// Two paths of one call that must be in one place, each as a path
/// inside it.
enum Same {
    Disk(Arc<Volume>, (u32, Vec<u8>), (u32, Vec<u8>)),
    Share(Arc<Share>, Pos, Pos),
}

/// Where the two paths of a rename or a link are: `EXDEV` when that is
/// two volumes or folders.
fn same_place(
    c: &Caller,
    (olddirfd, old, follow_old): (usize, &[u8], bool),
    (newdirfd, new): (usize, &[u8]),
) -> Result<Same, Errno> {
    let (old_at, old_in) = disk::locate(origin(c, olddirfd, old)?, old, follow_old)?;
    let (new_at, new_in) = disk::locate(origin(c, newdirfd, new)?, new, false)?;
    // What names the root of a volume or folder names a mount point,
    // which is in use whatever is asked of it.
    let at_root = |at: &Tree, path: &[u8]| match at {
        Tree::Disk(vol, start) => vol
            .lock()
            .walk_here(*start, path, follow_old)
            .is_ok_and(|found| found.name.is_empty()),
        Tree::Share(share, dir) => match share.resolve(dir, path, follow_old) {
            Ok(share::Walked::Found(pos)) => pos.names().is_empty(),
            _ => false,
        },
    };
    let in_share = |share: &Arc<Share>, dir: &[Vec<u8>], path: &[u8], follow| match share
        .resolve(dir, path, follow)?
    {
        share::Walked::Found(pos) => Ok(pos),
        share::Walked::Cross { .. } => Err(Errno::EXDEV),
    };
    match (&old_at, &new_at) {
        (Tree::Disk(a, old_start), Tree::Disk(b, new_start)) if Arc::ptr_eq(a, b) => Ok(
            Same::Disk(a.clone(), (*old_start, old_in), (*new_start, new_in)),
        ),
        (Tree::Share(a, old_dir), Tree::Share(b, new_dir)) if Arc::ptr_eq(a, b) => Ok(Same::Share(
            a.clone(),
            in_share(a, old_dir, &old_in, follow_old)?,
            in_share(a, new_dir, &new_in, false)?,
        )),
        _ if at_root(&old_at, &old_in) => Err(Errno::EBUSY),
        _ => Err(Errno::EXDEV),
    }
}

/// Tells the watches of a file that lost a name: it is gone with its
/// last one, and its link count changed otherwise.
fn told_gone(vol: &Locked, ino: u32, last: bool) {
    let what = if last {
        inotify::IN_DELETE_SELF
    } else {
        inotify::IN_ATTRIB
    };
    inotify::tell(vol.key(ino), what, 0, &[]);
}

/// The last name of a path that must name something new or something to
/// remove: the root, `.` and `..` have none.
fn leaf(found: &Found) -> Result<&[u8], Errno> {
    if found.name.is_empty() {
        Err(Errno::EBUSY)
    } else {
        Ok(&found.name)
    }
}

pub fn open(c: &Caller, dirfd: usize, path: usize, flags: usize, mode: usize) -> SysResult {
    let owner = c.process.owner_of_new_files();
    let path = read_path(path)?;
    let mut flags = flags as u32;
    if flags & fs::O_PATH != 0 {
        // Only a place to start from: nothing is made, cut or written.
        flags &= fs::O_PATH | fs::O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC;
    }
    let status = flags & fs::O_STATUS;
    if let Some(name) = shm::name_of(&path) {
        // `shm_open`: memory with a name, whatever the disk has there.
        if flags & fs::O_DIRECTORY != 0 {
            return Err(Errno::ENOTDIR);
        }
        let perm =
            mode as u32 & 0o7777 & !c.process.umask.load(core::sync::atomic::Ordering::Relaxed);
        let file = shm::open_named(
            name,
            flags & O_CREAT != 0,
            flags & O_EXCL != 0,
            flags & O_TRUNC != 0 && flags & O_ACCMODE != 0,
            perm,
        )?;
        return c
            .process
            .files
            .install(OpenFile::new(file, status), flags & O_CLOEXEC != 0, 0);
    }
    if let Some(file) = device(&path) {
        if flags & fs::O_DIRECTORY != 0 {
            return Err(Errno::ENOTDIR);
        }
        if flags & fs::O_DIRECT != 0 {
            return Err(Errno::EINVAL);
        }
        return c
            .process
            .files
            .install(OpenFile::new(file, status), flags & O_CLOEXEC != 0, 0);
    }
    let writes = flags & O_ACCMODE != 0 || flags & O_TRUNC != 0;
    let creating = flags & O_CREAT != 0;
    let follow = flags & O_NOFOLLOW == 0 && !(creating && flags & O_EXCL != 0);
    let now = time::realtime_ns();
    enum Opened {
        Disk(Arc<disk::Node>, bool),
        Share(ShareFile),
    }
    let perm = mode as u32 & 0o7777 & !c.process.umask.load(core::sync::atomic::Ordering::Relaxed);
    let in_share = |pos: Pos| {
        let share = pos.share.clone();
        match pos.kind() {
            Some(_) if creating && flags & O_EXCL != 0 => Err(Errno::EEXIST),
            Some(S_IFDIR) if writes || creating => Err(Errno::EISDIR),
            Some(S_IFDIR) => share.open(pos.names(), flags),
            Some(_) if flags & fs::O_DIRECTORY != 0 => Err(Errno::ENOTDIR),
            // The link itself was asked for, and a link cannot be opened.
            Some(S_IFLNK) => Err(Errno::ELOOP),
            Some(_) => share.open(pos.names(), flags),
            None if creating && path.ends_with(b"/") => Err(Errno::EISDIR),
            None if creating && pos.name.is_empty() => Err(Errno::EBUSY),
            None if creating => share.create(pos.dir, &pos.name, flags, perm),
            None => Err(Errno::ENOENT),
        }
        .map(Opened::Share)
    };
    let on_disk = |vol: &mut Locked, found: Found| {
        if (writes || creating) && vol.fs.is_read_only() {
            return Err(Errno::EROFS);
        }
        let (ino, kind) = match found.entry {
            Some(_) if creating && flags & O_EXCL != 0 => return Err(Errno::EEXIST),
            Some(entry) => entry,
            None if creating => {
                if path.ends_with(b"/") {
                    return Err(Errno::EISDIR);
                }
                let ino = vol
                    .fs
                    .create(
                        found.parent,
                        leaf(&found)?,
                        (S_IFREG | perm) as u16,
                        owner.0,
                        owner.1,
                        0,
                        now,
                    )
                    .map_err(errno)?;
                inotify::tell(vol.key(found.parent), inotify::IN_CREATE, 0, &found.name);
                (ino, S_IFREG)
            }
            None => return Err(Errno::ENOENT),
        };
        match kind {
            S_IFDIR if writes || creating => return Err(Errno::EISDIR),
            S_IFDIR => {}
            _ if flags & fs::O_DIRECTORY != 0 => return Err(Errno::ENOTDIR),
            S_IFREG => {}
            // The link itself was asked for, and a link cannot be opened.
            S_IFLNK => return Err(Errno::ELOOP),
            _ if flags & fs::O_PATH != 0 => {}
            // FIFOs, sockets and device nodes on disk are names only.
            _ => return Err(Errno::ENXIO),
        }
        Ok(Opened::Disk(
            vol.found_node(&found, ino, kind),
            found.entry.is_some(),
        ))
    };
    let (node, existed) = match with_place(c, dirfd, &path, follow, on_disk, in_share)? {
        Opened::Disk(node, existed) => (node, existed),
        Opened::Share(file) => {
            return c.process.files.install(
                OpenFile::new(Arc::new(file), status),
                flags & O_CLOEXEC != 0,
                0,
            );
        }
    };
    if writes && node.is_text() {
        return Err(Errno::ETXTBSY);
    }
    if flags & O_TRUNC != 0 && existed && node.kind == S_IFREG {
        node.truncate(0)?;
    }
    let file: Arc<dyn File> = Arc::new(DiskFile { node: node.clone() });
    let fd = c
        .process
        .files
        .install(OpenFile::new(file, status), flags & O_CLOEXEC != 0, 0)?;
    node.tell(inotify::IN_OPEN);
    Ok(fd)
}

/// What `stat` says of `/` and `/dev` when no disk is mounted.
fn bare_directory() -> Stat {
    Stat {
        ino: 1,
        mode: S_IFDIR | 0o755,
        nlink: 2,
        blksize: 4096,
        ..Stat::default()
    }
}

/// The metadata `(dirfd, path, flags)` names.
fn stat_at(c: &Caller, dirfd: usize, path: usize, flags: usize) -> Result<Stat, Errno> {
    let path = read_path(path)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return Ok(c.process.files.get(dirfd)?.file.stat());
    }
    if let Some(file) = device(&path) {
        return Ok(file.stat());
    }
    if matches!(path.as_slice(), b"/dev/shm" | b"/dev/shm/") {
        // Where `shm_open` keeps its names: there whatever the image has.
        return Ok(Stat {
            mode: S_IFDIR | 0o1777,
            ..bare_directory()
        });
    }
    if disk::root().is_none() {
        return match path.as_slice() {
            b"/" | b"/dev" | b"/dev/" | b"." | b"/." => Ok(bare_directory()),
            _ => Err(Errno::ENOENT),
        };
    }
    with_place(
        c,
        dirfd,
        &path,
        flags & AT_SYMLINK_NOFOLLOW == 0,
        |vol, found| {
            let (ino, _) = found.entry.ok_or(Errno::ENOENT)?;
            vol.stat(ino)
        },
        |pos| {
            pos.entry.ok_or(Errno::ENOENT)?;
            pos.share.stat(&pos.names())
        },
    )
}

fn write_stat(addr: usize, stat: &Stat) -> SysResult {
    let mut out = [0u8; STAT_MAX];
    let n = stat.encode(arch::ARCH, &mut out);
    uaccess::write(addr, &out[..n])?;
    Ok(0)
}

/// Extended attributes. No file system here keeps them, so a file has
/// none, as on a Linux file system without them: a list is empty and
/// anything else is `EOPNOTSUPP`, once the file is found. `follow` is
/// false for the `l` calls, which act on a symlink itself.
pub fn xattr(c: &Caller, path: usize, follow: bool, list: bool) -> SysResult {
    let flags = if follow { 0 } else { AT_SYMLINK_NOFOLLOW };
    stat_at(c, AT_FDCWD, path, flags)?;
    if list { Ok(0) } else { Err(Errno::EOPNOTSUPP) }
}

/// As [`xattr`], for the file open at `fd`.
pub fn fxattr(c: &Caller, fd: usize, list: bool) -> SysResult {
    c.process.files.get(fd)?;
    if list { Ok(0) } else { Err(Errno::EOPNOTSUPP) }
}

pub fn fstat(c: &Caller, fd: usize, buf: usize) -> SysResult {
    write_stat(buf, &c.process.files.get(fd)?.file.stat())
}

pub fn fstatat(c: &Caller, dirfd: usize, path: usize, buf: usize, flags: usize) -> SysResult {
    write_stat(buf, &stat_at(c, dirfd, path, flags)?)
}

pub fn statx(c: &Caller, dirfd: usize, path: usize, flags: usize, buf: usize) -> SysResult {
    let stat = stat_at(c, dirfd, path, flags)?;
    let mut out = [0u8; STATX_SIZE];
    stat.encode_statx(&mut out);
    uaccess::write(buf, &out)?;
    Ok(0)
}

/// `access`: everything runs as root, so what exists can be read and
/// written; only executing asks for a permission bit.
pub fn access(c: &Caller, dirfd: usize, path: usize, mode: usize, flags: usize) -> SysResult {
    const X_OK: usize = 1;
    const W_OK: usize = 2;
    if mode & !7 != 0 {
        return Err(Errno::EINVAL);
    }
    // The effective user and the real one can do the same.
    if flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return Err(Errno::EINVAL);
    }
    let stat = stat_at(c, dirfd, path, flags)?;
    if mode & X_OK != 0 && stat.mode & S_IFDIR == 0 && stat.mode & 0o111 == 0 {
        return Err(Errno::EACCES);
    }
    if mode & W_OK != 0
        && disk::volumes()
            .iter()
            .any(|vol| vol.dev == stat.dev && vol.read_only)
    {
        return Err(Errno::EROFS);
    }
    Ok(0)
}

pub fn readlink(c: &Caller, dirfd: usize, path: usize, buf: usize, len: usize) -> SysResult {
    let path = read_path(path)?;
    if len == 0 {
        return Err(Errno::EINVAL);
    }
    let target = if path == b"/proc/self/exe" {
        // Where a program looks for itself.
        let mut target = alloc::vec![b'/'];
        target.extend_from_slice(c.process.name.trim_start_matches('/').as_bytes());
        target
    } else if device(&path).is_some() || disk::root().is_none() {
        return Err(if device(&path).is_some() || path == b"/" {
            Errno::EINVAL
        } else {
            Errno::ENOENT
        });
    } else {
        with_place(
            c,
            dirfd,
            &path,
            false,
            |vol, found| match found.entry {
                Some((ino, S_IFLNK)) => vol.fs.readlink(ino).map_err(errno),
                Some(_) => Err(Errno::EINVAL),
                None => Err(Errno::ENOENT),
            },
            |pos| match pos.kind() {
                Some(S_IFLNK) => pos.share.readlink(&pos.names()),
                Some(_) => Err(Errno::EINVAL),
                None => Err(Errno::ENOENT),
            },
        )?
    };
    let n = target.len().min(len);
    uaccess::write(buf, &target[..n])?;
    Ok(n)
}

/// Makes the file a Unix socket is bound to and returns its volume and
/// inode. A name that exists is taken, whatever it names.
pub fn socket_create(c: &Caller, path: &[u8]) -> Result<(u64, u32), Errno> {
    let owner = c.process.owner_of_new_files();
    let perm = 0o777 & !c.process.umask.load(core::sync::atomic::Ordering::Relaxed);
    with_path(c, AT_FDCWD, path, false, |vol, found| {
        if found.entry.is_some() || found.name.is_empty() {
            return Err(Errno::EADDRINUSE);
        }
        if vol.fs.is_read_only() {
            return Err(Errno::EROFS);
        }
        let ino = vol
            .fs
            .create(
                found.parent,
                &found.name,
                (S_IFSOCK | perm) as u16,
                owner.0,
                owner.1,
                0,
                time::realtime_ns(),
            )
            .map_err(errno)?;
        Ok((vol.dev(), ino))
    })
}

/// The volume and inode of the socket file `path` names.
pub fn socket_find(c: &Caller, path: &[u8]) -> Result<(u64, u32), Errno> {
    with_path(c, AT_FDCWD, path, true, |vol, found| match found.entry {
        Some((ino, S_IFSOCK)) => Ok((vol.dev(), ino)),
        Some(_) => Err(Errno::ECONNREFUSED),
        None => Err(Errno::ENOENT),
    })
}

pub fn mkdir(c: &Caller, dirfd: usize, path: usize, mode: usize) -> SysResult {
    let owner = c.process.owner_of_new_files();
    let path = read_path(path)?;
    let perm = mode as u32 & 0o7777 & !c.process.umask.load(core::sync::atomic::Ordering::Relaxed);
    let in_share = |pos: Pos| {
        if pos.entry.is_some() || pos.name.is_empty() {
            return Err(Errno::EEXIST);
        }
        pos.share.mkdir(&pos.dir, &pos.name, perm).map(|()| 0)
    };
    let on_disk = |vol: &mut Locked, found: Found| {
        if found.entry.is_some() {
            return Err(Errno::EEXIST);
        }
        let name = if found.name.is_empty() {
            return Err(Errno::EEXIST);
        } else {
            &found.name
        };
        vol.fs
            .create(
                found.parent,
                name,
                (S_IFDIR | perm) as u16,
                owner.0,
                owner.1,
                0,
                time::realtime_ns(),
            )
            .map_err(errno)?;
        inotify::tell(
            vol.key(found.parent),
            inotify::IN_CREATE | inotify::IN_ISDIR,
            0,
            name,
        );
        Ok(0)
    };
    with_place(c, dirfd, &path, false, on_disk, in_share)
}

pub fn unlink(c: &Caller, dirfd: usize, path: usize, flags: usize) -> SysResult {
    if flags & !AT_REMOVEDIR != 0 {
        return Err(Errno::EINVAL);
    }
    let path = read_path(path)?;
    let directory = flags & AT_REMOVEDIR != 0;
    if let Some(name) = shm::name_of(&path)
        && shm::find_named(name).is_some()
    {
        if directory {
            return Err(Errno::ENOTDIR);
        }
        return shm::unlink_named(name).map(|()| 0);
    }
    // `rmdir(".")` is an error of its own; the root is merely busy.
    let nameless = || {
        if directory && path.ends_with(b".") {
            Errno::EINVAL
        } else {
            Errno::EBUSY
        }
    };
    let in_share = |pos: Pos| {
        let kind = pos.kind().ok_or(Errno::ENOENT)?;
        if pos.name.is_empty() {
            return Err(nameless());
        }
        if kind == S_IFDIR && !directory {
            return Err(Errno::EISDIR);
        }
        if kind != S_IFDIR && directory {
            return Err(Errno::ENOTDIR);
        }
        pos.share.unlink(&pos.dir, &pos.name, directory).map(|()| 0)
    };
    let on_disk = |vol: &mut Locked, found: Found| {
        if found.entry.is_none() {
            return Err(Errno::ENOENT);
        }
        if found.name.is_empty() {
            return Err(nameless());
        }
        let gone = vol
            .fs
            .unlink(found.parent, &found.name, directory, time::realtime_ns())
            .map_err(errno)?;
        if inotify::active() {
            let dir = if directory { inotify::IN_ISDIR } else { 0 };
            inotify::tell(
                vol.key(found.parent),
                inotify::IN_DELETE | dir,
                0,
                &found.name,
            );
            told_gone(vol, gone.ino, gone.last);
        }
        if gone.last {
            vol.orphaned(gone.ino)?;
        }
        Ok(0)
    };
    with_place(c, dirfd, &path, false, on_disk, in_share)
}

pub fn rename(
    c: &Caller,
    olddirfd: usize,
    old: usize,
    newdirfd: usize,
    new: usize,
    flags: usize,
) -> SysResult {
    const RENAME_NOREPLACE: usize = 1;
    if flags & !RENAME_NOREPLACE != 0 {
        // Exchanging two names and whiteouts are not offered.
        return Err(Errno::EINVAL);
    }
    let (old, new) = (read_path(old)?, read_path(new)?);
    let (vol, (old_start, old_in), (new_start, new_in)) =
        match same_place(c, (olddirfd, &old, false), (newdirfd, &new))? {
            Same::Disk(vol, from, to) => (vol, from, to),
            Same::Share(share, from, to) => {
                let kind = from.kind().ok_or(Errno::ENOENT)?;
                if from.name.is_empty() || to.name.is_empty() {
                    return Err(Errno::EBUSY);
                }
                if to.entry.is_some() && flags & RENAME_NOREPLACE != 0 {
                    return Err(Errno::EEXIST);
                }
                if kind != S_IFDIR && (old.ends_with(b"/") || new.ends_with(b"/")) {
                    return Err(Errno::ENOTDIR);
                }
                // A directory cannot move into itself or below itself.
                if kind == S_IFDIR && to.dir.starts_with(&from.names()) {
                    return Err(Errno::EINVAL);
                }
                share.rename((&from.dir, &from.name), (&to.dir, &to.name))?;
                return Ok(0);
            }
        };
    let mut vol = vol.lock();
    let from = vol.walk_here(old_start, &old_in, false)?;
    let (source, kind) = from.entry.ok_or(Errno::ENOENT)?;
    let to = vol.walk_here(new_start, &new_in, false)?;
    if from.name.is_empty() || to.name.is_empty() {
        return Err(Errno::EBUSY);
    }
    if to.entry.is_some() && flags & RENAME_NOREPLACE != 0 {
        return Err(Errno::EEXIST);
    }
    // A name that ends in a slash names a directory.
    if kind != S_IFDIR && (old.ends_with(b"/") || new.ends_with(b"/")) {
        return Err(Errno::ENOTDIR);
    }
    // A directory cannot move into itself or below itself.
    if kind == S_IFDIR {
        let mut at = to.parent;
        loop {
            if at == source {
                return Err(Errno::EINVAL);
            }
            if at == ROOT {
                break;
            }
            at = vol.fs.parent(at).map_err(errno)?;
        }
    }
    let replaced = vol
        .fs
        .rename(
            from.parent,
            &from.name,
            to.parent,
            &to.name,
            time::realtime_ns(),
        )
        .map_err(errno)?;
    vol.moved(source, &from, &to);
    if inotify::active() {
        let dir = if kind == S_IFDIR {
            inotify::IN_ISDIR
        } else {
            0
        };
        let cookie = inotify::cookie();
        inotify::tell(
            vol.key(from.parent),
            inotify::IN_MOVED_FROM | dir,
            cookie,
            &from.name,
        );
        inotify::tell(
            vol.key(to.parent),
            inotify::IN_MOVED_TO | dir,
            cookie,
            &to.name,
        );
        inotify::tell(vol.key(source), inotify::IN_MOVE_SELF, 0, &[]);
        if let Some(gone) = &replaced {
            told_gone(&vol, gone.ino, gone.last);
        }
    }
    if let Some(gone) = replaced.filter(|gone| gone.last) {
        vol.orphaned(gone.ino)?;
    }
    Ok(0)
}

pub fn link(
    c: &Caller,
    olddirfd: usize,
    old: usize,
    newdirfd: usize,
    new: usize,
    flags: usize,
) -> SysResult {
    if flags & !AT_SYMLINK_FOLLOW != 0 {
        return Err(Errno::EINVAL);
    }
    let (old, new) = (read_path(old)?, read_path(new)?);
    let follow = flags & AT_SYMLINK_FOLLOW != 0;
    let (vol, (old_start, old_in), (new_start, new_in)) =
        match same_place(c, (olddirfd, &old, follow), (newdirfd, &new))? {
            Same::Disk(vol, from, to) => (vol, from, to),
            Same::Share(share, from, to) => {
                if from.kind().ok_or(Errno::ENOENT)? == S_IFDIR {
                    return Err(Errno::EPERM);
                }
                if to.entry.is_some() || to.name.is_empty() {
                    return Err(Errno::EEXIST);
                }
                share.link(&from.names(), &to.dir, &to.name)?;
                return Ok(0);
            }
        };
    let mut vol = vol.lock();
    let (ino, kind) = vol
        .walk_here(old_start, &old_in, follow)?
        .entry
        .ok_or(Errno::ENOENT)?;
    if kind == S_IFDIR {
        return Err(Errno::EPERM);
    }
    let to = vol.walk_here(new_start, &new_in, false)?;
    if to.entry.is_some() || to.name.is_empty() {
        return Err(Errno::EEXIST);
    }
    vol.fs
        .link(ino, to.parent, &to.name, time::realtime_ns())
        .map_err(errno)?;
    inotify::tell(vol.key(to.parent), inotify::IN_CREATE, 0, &to.name);
    inotify::tell(vol.key(ino), inotify::IN_ATTRIB, 0, &[]);
    Ok(0)
}

pub fn symlink(c: &Caller, target: usize, dirfd: usize, path: usize) -> SysResult {
    let owner = c.process.owner_of_new_files();
    let (target, path) = (read_path(target)?, read_path(path)?);
    if target.is_empty() {
        return Err(Errno::ENOENT);
    }
    let in_share = |pos: Pos| {
        if pos.entry.is_some() || pos.name.is_empty() {
            return Err(Errno::EEXIST);
        }
        pos.share.symlink(&pos.dir, &pos.name, &target).map(|()| 0)
    };
    let on_disk = |vol: &mut Locked, found: Found| {
        if found.entry.is_some() || found.name.is_empty() {
            return Err(Errno::EEXIST);
        }
        vol.fs
            .symlink(
                found.parent,
                &found.name,
                &target,
                owner.0,
                owner.1,
                time::realtime_ns(),
            )
            .map_err(errno)?;
        inotify::tell(vol.key(found.parent), inotify::IN_CREATE, 0, &found.name);
        Ok(0)
    };
    with_place(c, dirfd, &path, false, on_disk, in_share)
}

/// Changes attributes of what `(dirfd, path)` names, or of the file behind
/// `dirfd` when `path` is null or empty and the call allows it.
fn set_attr(
    c: &Caller,
    dirfd: usize,
    path: usize,
    follow: bool,
    by_fd: bool,
    attr: &SetAttr,
) -> SysResult {
    let path = if path == 0 {
        Vec::new()
    } else {
        read_path(path)?
    };
    if path.is_empty() {
        if !by_fd {
            return Err(Errno::ENOENT);
        }
        let file = c.process.files.get(dirfd)?;
        if let Some(shared) = file.file.as_any().downcast_ref::<ShareFile>() {
            shared.set_attr(&to_host(attr))?;
            return Ok(0);
        }
        let Some(disk) = file.file.as_any().downcast_ref::<DiskFile>() else {
            // Devices and pipes keep their attributes.
            return Ok(0);
        };
        disk.set_attr(attr)?;
        return Ok(0);
    }
    if device(&path).is_some() {
        return Ok(0);
    }
    with_place(
        c,
        dirfd,
        &path,
        follow,
        |vol, found| {
            let (ino, kind) = found.entry.ok_or(Errno::ENOENT)?;
            vol.set_attr(ino, attr)?;
            if inotify::active() {
                let dir = if kind == S_IFDIR {
                    inotify::IN_ISDIR
                } else {
                    0
                };
                let what = inotify::IN_ATTRIB | dir;
                if !found.name.is_empty() {
                    inotify::tell(vol.key(found.parent), what, 0, &found.name);
                }
                inotify::tell(vol.key(ino), what, 0, &[]);
            }
            Ok(0)
        },
        |pos| {
            pos.entry.ok_or(Errno::ENOENT)?;
            pos.share.setattr(&pos.names(), &to_host(attr)).map(|()| 0)
        },
    )
}

/// Attributes to change, as a folder of the host is asked to.
fn to_host(attr: &SetAttr) -> p9::SetAttr {
    let mut set = p9::SetAttr::default();
    if let Some(mode) = attr.mode {
        set.valid |= p9::SET_MODE;
        set.mode = u32::from(mode);
    }
    if let Some(uid) = attr.uid {
        set.valid |= p9::SET_UID;
        set.uid = uid;
    }
    if let Some(gid) = attr.gid {
        set.valid |= p9::SET_GID;
        set.gid = gid;
    }
    if let Some(atime) = attr.atime {
        set.valid |= p9::SET_ATIME | p9::SET_ATIME_SET;
        set.atime = atime;
    }
    if let Some(mtime) = attr.mtime {
        set.valid |= p9::SET_MTIME | p9::SET_MTIME_SET;
        set.mtime = mtime;
    }
    set
}

pub fn chmod(c: &Caller, dirfd: usize, path: usize, mode: usize, by_fd: bool) -> SysResult {
    let attr = SetAttr {
        mode: Some(mode as u16 & 0o7777),
        ..SetAttr::default()
    };
    set_attr(c, dirfd, path, true, by_fd, &attr)
}

pub fn chown(
    c: &Caller,
    dirfd: usize,
    path: usize,
    uid: usize,
    gid: usize,
    flags: usize,
    by_fd: bool,
) -> SysResult {
    // -1 leaves an owner as it is.
    let id = |value: usize| (value as u32 != u32::MAX).then_some(value as u32);
    let attr = SetAttr {
        uid: id(uid),
        gid: id(gid),
        ..SetAttr::default()
    };
    set_attr(
        c,
        dirfd,
        path,
        flags & AT_SYMLINK_NOFOLLOW == 0,
        by_fd || flags & AT_EMPTY_PATH != 0,
        &attr,
    )
}

pub fn utimensat(c: &Caller, dirfd: usize, path: usize, times: usize, flags: usize) -> SysResult {
    const UTIME_NOW: u64 = 0x3fff_ffff;
    const UTIME_OMIT: u64 = 0x3fff_fffe;
    let now = time::realtime_ns();
    let mut attr = SetAttr {
        atime: Some(now),
        mtime: Some(now),
        ..SetAttr::default()
    };
    if times != 0 {
        let raw = uaccess::read::<32>(times)?;
        let one = |at: usize| match uaccess::get_u64(&raw, at + 8) {
            UTIME_NOW => Ok(Some(now)),
            UTIME_OMIT => Ok(None),
            nsec if nsec < 1_000_000_000 => Ok(Some(
                uaccess::get_u64(&raw, at)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(nsec),
            )),
            _ => Err(Errno::EINVAL),
        };
        attr.atime = one(0)?;
        attr.mtime = one(16)?;
    }
    set_attr(
        c,
        dirfd,
        path,
        flags & AT_SYMLINK_NOFOLLOW == 0,
        true,
        &attr,
    )
}

pub fn truncate(c: &Caller, path: usize, len: usize) -> SysResult {
    if (len as isize) < 0 {
        return Err(Errno::EINVAL);
    }
    let path = read_path(path)?;
    let node = with_place(
        c,
        AT_FDCWD,
        &path,
        true,
        |vol, found| match found.entry {
            Some((ino, S_IFREG)) => Ok(Some(vol.found_node(&found, ino, S_IFREG))),
            Some((_, S_IFDIR)) => Err(Errno::EISDIR),
            Some(_) => Err(Errno::EINVAL),
            None => Err(Errno::ENOENT),
        },
        |pos| match pos.kind() {
            Some(S_IFREG) => {
                let set = p9::SetAttr {
                    valid: p9::SET_SIZE,
                    size: len as u64,
                    ..p9::SetAttr::default()
                };
                pos.share.setattr(&pos.names(), &set).map(|()| None)
            }
            Some(S_IFDIR) => Err(Errno::EISDIR),
            Some(_) => Err(Errno::EINVAL),
            None => Err(Errno::ENOENT),
        },
    )?;
    if let Some(node) = node {
        node.truncate(len as u64)?;
    }
    Ok(0)
}

pub fn ftruncate(c: &Caller, fd: usize, len: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    if (len as isize) < 0 || !file.writable() {
        return Err(Errno::EINVAL);
    }
    if let Some(shared) = file.file.as_any().downcast_ref::<ShareFile>() {
        shared.truncate(len as u64)?;
        return Ok(0);
    }
    match file.file.as_any().downcast_ref::<DiskFile>() {
        Some(on_disk) => on_disk.truncate(len as u64)?,
        None => file.file.truncate(len as u64)?,
    }
    Ok(0)
}

/// `fallocate` with mode 0: the file is at least `offset + len` long
/// afterwards, and what is written there does not find the disk full. The
/// disk does not know that it was set aside: it is until the machine ends.
pub fn fallocate(c: &Caller, fd: usize, mode: usize, offset: usize, len: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    if !file.writable() {
        return Err(Errno::EBADF);
    }
    let any = file.file.as_any();
    if any.is::<ShareFile>() {
        // The host's folder has no such request: a C library that is told
        // so writes the file full instead.
        return Err(Errno::EOPNOTSUPP);
    }
    let (disk, memory) = (
        any.downcast_ref::<DiskFile>(),
        any.downcast_ref::<shm::MemFile>(),
    );
    if disk.is_none() && memory.is_none() {
        return Err(Errno::ENODEV);
    }
    if mode != 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    let end = offset
        .checked_add(len)
        .filter(|_| len > 0 && offset as isize >= 0)
        .ok_or(Errno::EINVAL)?;
    if end as isize <= 0 {
        return Err(Errno::EFBIG);
    }
    match (disk, memory) {
        (Some(disk), _) => disk.allocate(offset as u64, end as u64)?,
        (None, Some(memory)) => memory.object.allocate(offset as u64, end as u64)?,
        (None, None) => {}
    }
    Ok(0)
}

pub fn fsync(c: &Caller, fd: usize, data_only: bool) -> SysResult {
    c.process.files.get(fd)?.file.sync(data_only).map(|()| 0)
}

/// `sync_file_range`: a hint to start writing a range out, or with both
/// waits an order to have it on the disk. The hint needs nothing done,
/// the kernel writes out on its own; the order is kept by syncing the
/// file's data, which covers any range of it.
pub fn sync_file_range(
    c: &Caller,
    fd: usize,
    offset: usize,
    len: usize,
    flags: usize,
) -> SysResult {
    const WAIT_BEFORE: usize = 1;
    const WRITE: usize = 2;
    const WAIT_AFTER: usize = 4;
    if flags & !(WAIT_BEFORE | WRITE | WAIT_AFTER) != 0
        || (offset as i64) < 0
        || (len as i64) < 0
        || (offset as i64).checked_add(len as i64).is_none()
    {
        return Err(Errno::EINVAL);
    }
    let file = c.process.files.get(fd)?;
    if !file.file.seekable() {
        return Err(Errno::ESPIPE);
    }
    if flags & WRITE != 0 && flags & WAIT_AFTER != 0 {
        file.file.sync(true)?;
    }
    Ok(0)
}

pub fn sync() -> SysResult {
    let mut result = Ok(0);
    for vol in disk::volumes() {
        if !vol.read_only {
            // Every volume is synced, whatever one of them answers.
            result = result.and(vol.sync().map(|()| 0));
        }
    }
    result
}

pub fn lseek(c: &Caller, fd: usize, offset: usize, whence: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    if !file.file.seekable() {
        return Err(Errno::ESPIPE);
    }
    let offset = offset as i64;
    let mut pos = file.pos.lock();
    let size = || file.file.size().map(|s| s as i64);
    let new = match whence {
        0 => offset,
        1 => (*pos as i64).checked_add(offset).ok_or(Errno::EOVERFLOW)?,
        2 => size()?.checked_add(offset).ok_or(Errno::EOVERFLOW)?,
        // SEEK_DATA and SEEK_HOLE: holes are not reported, which the
        // interface allows: all of the file is data and its end a hole.
        3 if offset < size()? => offset,
        4 if offset < size()? => size()?,
        3 | 4 => return Err(Errno::ENXIO),
        _ => return Err(Errno::EINVAL),
    };
    if new < 0 {
        return Err(Errno::EINVAL);
    }
    *pos = new as u64;
    Ok(new as usize)
}

pub fn pread(c: &Caller, fd: usize, mut io: UserIo, offset: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    if !file.readable() {
        return Err(Errno::EBADF);
    }
    if (offset as isize) < 0 {
        return Err(Errno::EINVAL);
    }
    file.file.read_at(&mut io, offset as u64)
}

pub fn pwrite(c: &Caller, fd: usize, mut io: UserIo, offset: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    if !file.writable() {
        return Err(Errno::EBADF);
    }
    if (offset as isize) < 0 {
        return Err(Errno::EINVAL);
    }
    file.write_at(&mut io, offset as u64)
}

/// `getdents64`: the entries of a directory as `linux_dirent64` records.
/// `.` and `..` are not stored on disk: they are the first two.
pub fn getdents(c: &Caller, fd: usize, buf: usize, len: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    if !file.readable() {
        return Err(Errno::EBADF);
    }
    if let Some(dir) = file.file.as_any().downcast_ref::<ShareFile>() {
        return share_getdents(&file, dir, buf, len);
    }
    let dir = file
        .file
        .as_any()
        .downcast_ref::<DiskFile>()
        .ok_or(Errno::ENOTDIR)?;
    let mut pos = file.pos.lock();
    let len = len.min(1 << 20);
    let mut out = Vec::new();
    let record = |out: &mut Vec<u8>, ino: u64, next: u64, kind: u8, name: &[u8]| {
        // Header of 19 bytes, the name, its terminator, padded to 8.
        let size = (19 + name.len() + 1).next_multiple_of(8);
        if out.len() + size > len {
            return false;
        }
        let start = out.len();
        out.extend_from_slice(&ino.to_le_bytes());
        out.extend_from_slice(&next.to_le_bytes());
        out.extend_from_slice(&(size as u16).to_le_bytes());
        out.push(kind);
        out.extend_from_slice(name);
        out.resize(start + size, 0);
        true
    };
    let mut at = *pos;
    let mut full = false;
    if at == 0 {
        full = !record(&mut out, u64::from(dir.node.ino), 1, 4, b".");
        at += u64::from(!full);
    }
    if at == 1 && !full {
        let parent = dir.node.vol.lock().fs.parent(dir.node.ino).map_err(errno)?;
        full = !record(&mut out, u64::from(parent), 2, 4, b"..");
        at += u64::from(!full);
    }
    while !full && at >= 2 {
        // The file system's own cookies follow the two made-up entries.
        let entries = dir.entries(at - 2, 64)?;
        if entries.is_empty() {
            break;
        }
        for e in &entries {
            if !record(&mut out, u64::from(e.ino), e.next + 2, e.kind, &e.name) {
                full = true;
                break;
            }
            at = e.next + 2;
        }
    }
    if out.is_empty() && full {
        // Not even one entry fits the buffer.
        return Err(Errno::EINVAL);
    }
    uaccess::write(buf, &out)?;
    *pos = at;
    Ok(out.len())
}

/// `getdents64` of a directory in a folder of the host, whose server
/// lists `.` and `..` itself and names where each entry is followed.
fn share_getdents(file: &OpenFile, dir: &ShareFile, buf: usize, len: usize) -> SysResult {
    let mut pos = file.pos.lock();
    let len = len.min(1 << 20);
    let mut out = Vec::new();
    let mut at = *pos;
    'fill: loop {
        let entries = dir.entries(at)?;
        if entries.is_empty() {
            break;
        }
        for e in &entries {
            let size = (19 + e.name.len() + 1).next_multiple_of(8);
            if out.len() + size > len {
                if out.is_empty() {
                    // Not even one entry fits the buffer.
                    return Err(Errno::EINVAL);
                }
                break 'fill;
            }
            let start = out.len();
            out.extend_from_slice(&e.qid.path.to_le_bytes());
            out.extend_from_slice(&e.next.to_le_bytes());
            out.extend_from_slice(&(size as u16).to_le_bytes());
            out.push(e.kind);
            out.extend_from_slice(&e.name);
            out.resize(start + size, 0);
            at = e.next;
        }
    }
    uaccess::write(buf, &out)?;
    *pos = at;
    Ok(out.len())
}

/// `statfs`: the volume or folder `path` is in.
pub fn statfs(c: &Caller, path: usize, buf: usize) -> SysResult {
    let path = read_path(path)?;
    if device(&path).is_some() || disk::root().is_none() {
        return Err(Errno::ENOSYS);
    }
    let place = with_place(
        c,
        AT_FDCWD,
        &path,
        true,
        |vol, found| {
            found.entry.ok_or(Errno::ENOENT)?;
            Ok(Ok(vol.volume().clone()))
        },
        |pos| {
            pos.entry.ok_or(Errno::ENOENT)?;
            Ok(Err(pos.share))
        },
    )?;
    match place {
        Ok(vol) => write_statfs(&vol, buf),
        Err(share) => write_share_statfs(&share, buf),
    }
}

/// `fstatfs`: the volume or folder the file of `fd` is in.
pub fn fstatfs(c: &Caller, fd: usize, buf: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    if let Some(shared) = file.file.as_any().downcast_ref::<ShareFile>() {
        return write_share_statfs(shared.share(), buf);
    }
    match file.file.node() {
        Some(node) => write_statfs(&node.vol, buf),
        None => Err(Errno::ENOSYS),
    }
}

/// What the host says of the file system its folder is in. The sizes
/// are the host's, in the host's blocks.
fn write_share_statfs(share: &Arc<Share>, buf: usize) -> SysResult {
    let stats = share.statfs()?;
    let mut out = [0u8; 120];
    let fields = [
        // f_type: the number Linux gives 9p (V9FS_MAGIC); f_bsize.
        0x0102_1997,
        u64::from(stats.bsize),
        stats.blocks,
        stats.bfree,
        stats.bavail,
        stats.files,
        stats.ffree,
        // f_fsid.
        share.dev,
        NAME_MAX as u64,
        // f_frsize, f_flags.
        u64::from(stats.bsize),
        0,
    ];
    for (i, value) in fields.iter().enumerate() {
        uaccess::put_u64(&mut out, i * 8, *value);
    }
    uaccess::write(buf, &out)?;
    Ok(0)
}

fn write_statfs(vol: &Arc<Volume>, buf: usize) -> SysResult {
    let stats = vol.lock().fs.stats();
    let mut out = [0u8; 120];
    let fields = [
        // f_type: Burrow's own number ("BRRW"); f_bsize.
        0x4252_5257,
        4096,
        stats.blocks,
        stats.free_blocks,
        stats.free_blocks,
        stats.inodes,
        stats.free_inodes,
        // f_fsid.
        vol.dev,
        NAME_MAX as u64,
        // f_frsize, f_flags.
        4096,
        0,
    ];
    for (i, value) in fields.iter().enumerate() {
        uaccess::put_u64(&mut out, i * 8, *value);
    }
    uaccess::write(buf, &out)?;
    Ok(0)
}

pub fn chdir(c: &Caller, path: usize) -> SysResult {
    let path = read_path(path)?;
    let cwd = with_place(
        c,
        AT_FDCWD,
        &path,
        true,
        |vol, found| match found.entry {
            Some((ino, S_IFDIR)) => Ok(Cwd::Disk(vol.node(ino, S_IFDIR))),
            Some(_) => Err(Errno::ENOTDIR),
            None => Err(Errno::ENOENT),
        },
        |pos| match pos.kind() {
            Some(S_IFDIR) => Ok(Cwd::Share(pos.share.clone(), pos.names())),
            Some(_) => Err(Errno::ENOTDIR),
            None => Err(Errno::ENOENT),
        },
    )?;
    // The old directory is let go of outside the lock.
    let old = c.process.cwd.lock().replace(cwd);
    drop(old);
    Ok(0)
}

pub fn fchdir(c: &Caller, fd: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    let cwd = match file.file.as_any().downcast_ref::<ShareFile>() {
        Some(dir) if dir.is_dir() => Cwd::Share(dir.share().clone(), dir.names().clone()),
        Some(_) => return Err(Errno::ENOTDIR),
        None => Cwd::Disk(
            file.file
                .node()
                .filter(|node| node.kind == S_IFDIR)
                .ok_or(Errno::ENOTDIR)?
                .clone(),
        ),
    };
    let old = c.process.cwd.lock().replace(cwd);
    drop(old);
    Ok(0)
}

/// `getcwd`: the path from the root to the working directory, found by
/// climbing: each directory knows its parent, and the parent its name.
pub fn getcwd(c: &Caller, buf: usize, len: usize) -> SysResult {
    let cwd = c.process.cwd.lock().clone();
    let mut names: Vec<Vec<u8>> = Vec::new();
    // The volume the climb is in and the directory it stands on. A
    // folder of the host is climbed by the names that led into it.
    let mut at = match &cwd {
        Some(Cwd::Disk(node)) => Some((node.vol.clone(), node.ino)),
        Some(Cwd::Share(share, dir)) => {
            names.extend(dir.iter().rev().cloned());
            share.mounted_on()
        }
        None => None,
    };
    while let Some((volume, dir)) = at.take() {
        if dir == ROOT {
            // Out of a mounted volume, into the directory it covers.
            at = volume.mounted_on();
            continue;
        }
        let mut vol = volume.lock();
        let mut at_ino = dir;
        while at_ino != ROOT {
            let parent = vol.fs.parent(at_ino).map_err(errno)?;
            let mut cookie = 0;
            let name = 'search: loop {
                let entries = vol.fs.readdir(parent, cookie, 64).map_err(errno)?;
                let Some(last) = entries.last() else {
                    // Removed: it has no path any more.
                    return Err(Errno::ENOENT);
                };
                cookie = last.next;
                if let Some(e) = entries.iter().find(|e| e.ino == at_ino) {
                    break 'search e.name.clone();
                }
            };
            names.push(name);
            at_ino = parent;
        }
        drop(vol);
        at = volume.mounted_on();
    }
    let mut path = Vec::new();
    for name in names.iter().rev() {
        path.push(b'/');
        path.extend_from_slice(name);
    }
    if path.is_empty() {
        path.push(b'/');
    }
    path.push(0);
    if path.len() > len {
        return Err(Errno::ERANGE);
    }
    uaccess::write(buf, &path)?;
    Ok(path.len())
}

/// `inotify_add_watch`: what the path names, on a volume, is watched by
/// the instance `fd`. In a folder of the host the watch is made and says
/// nothing.
pub fn inotify_add_watch(c: &Caller, fd: usize, path: usize, mask: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    let instance = file
        .file
        .as_any()
        .downcast_ref::<inotify::Inotify>()
        .ok_or(Errno::EINVAL)?;
    let path = read_path(path)?;
    let mask = mask as u32;
    let follow = mask & inotify::IN_DONT_FOLLOW == 0;
    let (key, is_dir) = with_place(
        c,
        AT_FDCWD,
        &path,
        follow,
        |vol, found| {
            let (ino, kind) = found.entry.ok_or(Errno::ENOENT)?;
            Ok((vol.key(ino), kind == S_IFDIR))
        },
        |pos| {
            let kind = pos.kind().ok_or(Errno::ENOENT)?;
            // A key no volume has: the address of the folder, and the
            // largest inode.
            Ok((
                (Arc::as_ptr(&pos.share) as usize, u32::MAX),
                kind == S_IFDIR,
            ))
        },
    )?;
    instance.add(key, mask, is_dir).map(|wd| wd as usize)
}

pub fn inotify_rm_watch(c: &Caller, fd: usize, wd: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    let instance = file
        .file
        .as_any()
        .downcast_ref::<inotify::Inotify>()
        .ok_or(Errno::EINVAL)?;
    instance.remove(wd as i32).map(|()| 0)
}

//! Burrow images on the host: the file system code of the kernel, run over
//! a file.
//!
//! The same implementation formats, fills, checks and reads an image here
//! and mounts it in the kernel, so there is one definition of the format.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jk_core::block::{BlockDevice, IoError, SECTOR, check_range};
use jk_core::burrow::format::{BLOCK, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use jk_core::burrow::{FormatOptions, Fs, FsError};
use jk_core::manifest::{self, Manifest};

pub mod calls;
pub mod tar;
pub mod tfs;

/// The root directory's inode.
pub const ROOT: u32 = 2;
/// The smallest image worth making: room for the journal and a little.
pub const SIZE_MIN: u64 = 4 << 20;

/// A file used as a disk.
pub struct FileDisk {
    file: Mutex<File>,
    sectors: u64,
    read_only: bool,
}

impl FileDisk {
    pub fn open(path: &Path, read_only: bool) -> Result<FileDisk, String> {
        let file = File::options()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let len = file
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?
            .len();
        Ok(FileDisk {
            file: Mutex::new(file),
            sectors: len / SECTOR as u64,
            read_only,
        })
    }

    /// Creates (or empties) an image of `size` bytes.
    pub fn create(path: &Path, size: u64) -> Result<FileDisk, String> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .and_then(|f| f.set_len(size).map(|()| f))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(FileDisk {
            file: Mutex::new(file),
            sectors: size / SECTOR as u64,
            read_only: false,
        })
    }

    fn with<T>(
        &self,
        sector: u64,
        f: impl FnOnce(&mut File) -> std::io::Result<T>,
    ) -> Result<T, IoError> {
        let mut file = self.file.lock().map_err(|_| IoError::Device)?;
        file.seek(SeekFrom::Start(sector * SECTOR as u64))
            .and_then(|_| f(&mut file))
            .map_err(|_| IoError::Device)
    }
}

impl BlockDevice for FileDisk {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&self, sector: u64, buf: &mut [u8]) -> Result<(), IoError> {
        check_range(self.sectors, sector, buf.len())?;
        self.with(sector, |f| f.read_exact(buf))
    }

    fn write(&self, sector: u64, buf: &[u8]) -> Result<(), IoError> {
        check_range(self.sectors, sector, buf.len())?;
        if self.read_only {
            return Err(IoError::ReadOnly);
        }
        self.with(sector, |f| f.write_all(buf))
    }

    fn flush(&self) -> Result<(), IoError> {
        if self.read_only {
            return Ok(());
        }
        self.with(0, |f| f.sync_data())
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}

/// How an image is made.
#[derive(Debug, Clone, Default)]
pub struct Build {
    /// Size in bytes; `None` picks one that fits the contents.
    pub size: Option<u64>,
    /// The directory whose contents fill the image.
    pub from: Option<PathBuf>,
    /// A POSIX tar archive whose contents fill the image (mutually exclusive
    /// with `from`). Preserves modes, symbolic links, hard links and
    /// case-sensitive names on every host OS.
    pub from_tar: Option<PathBuf>,
    pub label: String,
    /// `None` draws one at random; a fixed one makes the image a function
    /// of its inputs.
    pub uuid: Option<[u8; 16]>,
    /// Seconds since 1970 for every time stamp in the image; `None` keeps
    /// each file's own modification time and stamps the rest with now.
    pub time: Option<u64>,
    /// The owner of every file when `preserve_owners` is false. Host owners
    /// mean nothing in the VM.
    pub uid: u32,
    pub gid: u32,
    /// When true (used by `--from-tar` without `--owner`), keep each tar
    /// entry's own `uid` and `gid` instead of applying `(uid, gid)`.
    pub preserve_owners: bool,
    /// What the image runs; `None` for a volume, which runs nothing.
    pub manifest: Option<Manifest>,
}

/// What went into an image.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Built {
    pub size: u64,
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    /// Entries that are neither and were left out (sockets, devices).
    pub skipped: u64,
    pub bytes: u64,
}

fn fs_error(what: &str, e: FsError) -> String {
    match e {
        FsError::NoSpace => format!("{what}: the image is full"),
        e => format!("{what}: {e:?}"),
    }
}

fn random_uuid() -> Result<[u8; 16], String> {
    let mut uuid = [0u8; 16];
    os_random(&mut uuid)?;
    // Version 4, variant 1: a random UUID as others expect to read it.
    uuid[6] = uuid[6] & 0x0f | 0x40;
    uuid[8] = uuid[8] & 0x3f | 0x80;
    Ok(uuid)
}

#[cfg(unix)]
fn os_random(buf: &mut [u8]) -> Result<(), String> {
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .map_err(|e| format!("/dev/urandom: {e} (pass --uuid)"))
}

/// The system's random generator, called as the standard library calls it
/// on Windows 10 and later. A crate such as `getrandom` would do the same
/// and would be the workspace's first third-party dependency.
#[cfg(windows)]
fn os_random(buf: &mut [u8]) -> Result<(), String> {
    #[link(name = "bcryptprimitives", kind = "raw-dylib")]
    unsafe extern "system" {
        fn ProcessPrng(data: *mut u8, len: usize) -> i32;
    }
    // SAFETY: the pointer and length describe `buf`, which is writable and
    // lives across the call. ProcessPrng writes at most `len` bytes there.
    if unsafe { ProcessPrng(buf.as_mut_ptr(), buf.len()) } == 0 {
        return Err("ProcessPrng failed (pass --uuid)".to_string());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn os_random(_: &mut [u8]) -> Result<(), String> {
    Err("no random source on this host (pass --uuid)".to_string())
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u16 {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & 0o7777) as u16
}

#[cfg(not(unix))]
fn mode_of(meta: &std::fs::Metadata) -> u16 {
    if meta.is_dir() || !meta.permissions().readonly() {
        0o755
    } else {
        0o555
    }
}

/// What identifies a file on the host, to keep hard links as links.
#[cfg(unix)]
fn identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    (meta.nlink() > 1).then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity(_: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn mtime_ns(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

struct Filler<'a> {
    fs: Fs,
    build: &'a Build,
    now_ns: u64,
    links: HashMap<(u64, u64), u32>,
    built: Built,
}

impl Filler<'_> {
    fn stamp(&self, meta: &std::fs::Metadata) -> u64 {
        match self.build.time {
            Some(_) => self.now_ns,
            None => mtime_ns(meta),
        }
    }

    fn directory(&mut self, host: &Path, dir: u32) -> Result<(), String> {
        let mut entries: Vec<_> = std::fs::read_dir(host)
            .and_then(|d| d.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("{}: {e}", host.display()))?;
        // The order of a directory listing is the host's business; sorted,
        // the same tree always gives the same image.
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            let meta =
                std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let (uid, gid) = (self.build.uid, self.build.gid);
            let time = self.stamp(&meta);
            let what = path.display().to_string();
            if meta.is_dir() {
                let ino = self
                    .fs
                    .create(dir, name, S_IFDIR | mode_of(&meta), uid, gid, 0, time)
                    .map_err(|e| fs_error(&what, e))?;
                self.built.directories += 1;
                self.directory(&path, ino)?;
            } else if meta.is_symlink() {
                let target = std::fs::read_link(&path).map_err(|e| format!("{what}: {e}"))?;
                self.fs
                    .symlink(
                        dir,
                        name,
                        target.as_os_str().as_encoded_bytes(),
                        uid,
                        gid,
                        time,
                    )
                    .map_err(|e| fs_error(&what, e))?;
                self.built.symlinks += 1;
            } else if meta.is_file() {
                let id = identity(&meta);
                if let Some(&ino) = id.and_then(|id| self.links.get(&id)) {
                    self.fs
                        .link(ino, dir, name, time)
                        .map_err(|e| fs_error(&what, e))?;
                    continue;
                }
                let ino = self
                    .fs
                    .create(dir, name, S_IFREG | mode_of(&meta), uid, gid, 0, time)
                    .map_err(|e| fs_error(&what, e))?;
                let mut file = File::open(&path).map_err(|e| format!("{what}: {e}"))?;
                let mut buf = vec![0u8; 1 << 20];
                let mut offset = 0u64;
                loop {
                    // Whole blocks except at the end, so that a file is
                    // one run of blocks.
                    let mut len = 0;
                    while len < buf.len() {
                        match file
                            .read(&mut buf[len..])
                            .map_err(|e| format!("{what}: {e}"))?
                        {
                            0 => break,
                            n => len += n,
                        }
                    }
                    if len == 0 {
                        break;
                    }
                    self.fs
                        .write(ino, offset, &buf[..len], time)
                        .map_err(|e| fs_error(&what, e))?;
                    offset += len as u64;
                }
                if let Some(id) = id {
                    self.links.insert(id, ino);
                }
                self.built.files += 1;
                self.built.bytes += offset;
            } else {
                self.built.skipped += 1;
            }
        }
        Ok(())
    }
}

/// An estimate of the image a directory needs: its data in whole blocks,
/// an inode and a share of a directory block per entry, the journal and
/// the fixed parts, and a tenth more.
fn estimate(dir: &Path) -> Result<u64, String> {
    fn walk(dir: &Path, blocks: &mut u64, entries: &mut u64) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = std::fs::symlink_metadata(entry.path())?;
            *entries += 1;
            if meta.is_dir() {
                *blocks += 1;
                walk(&entry.path(), blocks, entries)?;
            } else if meta.is_file() {
                *blocks += meta.len().div_ceil(BLOCK as u64);
            }
        }
        Ok(())
    }
    let (mut blocks, mut entries) = (0, 0);
    walk(dir, &mut blocks, &mut entries).map_err(|e| format!("{}: {e}", dir.display()))?;
    let bytes = blocks * BLOCK as u64 + entries * 512;
    Ok((bytes + bytes / 10 + SIZE_MIN).next_multiple_of(1 << 20))
}

/// Makes an image at `image`.
pub fn build(image: &Path, build: &Build) -> Result<Built, String> {
    if build.label.len() > 32 {
        return Err("the label is longer than 32 bytes".into());
    }
    if let Some(m) = &build.manifest {
        // Before anything is made: a manifest that cannot be written
        // leaves no image behind.
        m.encode().map_err(|e| format!("the manifest: {e:?}"))?;
    }
    if build.from.is_some() && build.from_tar.is_some() {
        return Err("--from and --from-tar cannot be used together".into());
    }
    let fixed = build.size.is_some();
    let mut size = match (build.size, &build.from, &build.from_tar) {
        (Some(size), _, _) => size,
        (None, Some(from), _) => estimate(from)?,
        (None, None, Some(archive)) => tar::estimate(archive)?,
        (None, None, None) => return Err("an empty image needs a size".into()),
    };
    if size < SIZE_MIN || size % BLOCK as u64 != 0 {
        return Err(format!(
            "the size must be a multiple of {BLOCK} bytes, at least {} MiB",
            SIZE_MIN >> 20
        ));
    }
    let uuid = match build.uuid {
        Some(uuid) => uuid,
        None => random_uuid()?,
    };
    let now_ns = match build.time {
        Some(seconds) => seconds.saturating_mul(1_000_000_000),
        None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    };
    let mut label = [0u8; 32];
    label[..build.label.len()].copy_from_slice(build.label.as_bytes());
    // An estimate can fall short (a tree of many tiny directories): grow
    // and start again rather than leave half an image.
    for _ in 0..12 {
        let disk = Arc::new(FileDisk::create(image, size)?);
        let options = FormatOptions {
            label,
            uuid,
            now_ns,
            root_uid: build.uid,
            root_gid: build.gid,
            ..FormatOptions::default()
        };
        Fs::format(&*disk, &options).map_err(|e| fs_error("formatting", e))?;
        let fs = Fs::mount(disk.clone()).map_err(|e| fs_error("mounting the new image", e))?;
        let mut filler = Filler {
            fs,
            build,
            now_ns,
            links: HashMap::new(),
            built: Built::default(),
        };
        let filled = match (&build.from, &build.from_tar) {
            (Some(from), _) => filler.directory(from, ROOT),
            (None, Some(archive)) => {
                let owner_override = (!build.preserve_owners).then_some((build.uid, build.gid));
                let fixed_time = build.time.map(|_| now_ns);
                tar::fill(&mut filler.fs, archive, owner_override, fixed_time).map(|b| {
                    filler.built = b;
                })
            }
            (None, None) => Ok(()),
        };
        let filled = filled.and_then(|()| match &build.manifest {
            Some(m) => runnable(&mut filler.fs, m),
            None => Ok(()),
        });
        match filled {
            Ok(()) => {
                filler
                    .fs
                    .unmount()
                    .map_err(|e| fs_error("writing the image", e))?;
                if let Some(m) = &build.manifest
                    && let Err(e) = manifest::store(&*disk, Some(m))
                {
                    let _ = std::fs::remove_file(image);
                    return Err(format!("writing the manifest: {e:?}"));
                }
                filler.built.size = size;
                return Ok(filler.built);
            }
            Err(e) if !fixed && e.ends_with("the image is full") => {
                size += (size / 4).next_multiple_of(1 << 20)
            }
            Err(e) => {
                drop(filler);
                let _ = std::fs::remove_file(image);
                return Err(e);
            }
        }
    }
    let _ = std::fs::remove_file(image);
    Err("the contents do not fit an image of any size tried".into())
}

/// Whether an image can run what its manifest says: the program is a file
/// in it, through whatever links, and the directory it starts in is one.
/// An image that cannot start is better not made.
fn runnable(fs: &mut Fs, m: &Manifest) -> Result<(), String> {
    if let Some(program) = &m.program {
        let ino = follow(fs, program)?;
        let inode = fs.getattr(ino).map_err(|e| fs_error(program, e))?;
        if inode.mode & S_IFMT != S_IFREG {
            return Err(format!("{program}: the program is not a file"));
        }
        if inode.mode & 0o111 == 0 {
            return Err(format!(
                "{program}: the program may not be executed (mode {:o})",
                inode.mode & 0o7777
            ));
        }
    }
    if let Some(cwd) = &m.cwd {
        let ino = follow(fs, cwd)?;
        let inode = fs.getattr(ino).map_err(|e| fs_error(cwd, e))?;
        if inode.mode & S_IFMT != S_IFDIR {
            return Err(format!("{cwd}: the directory to start in is not one"));
        }
    }
    Ok(())
}

/// Finds the inode a path leads to, following symbolic links as the
/// kernel will, the last one included.
pub fn follow(fs: &mut Fs, path: &str) -> Result<u32, String> {
    // Names still to walk, the next one last.
    let mut left: Vec<Vec<u8>> = path
        .split('/')
        .rev()
        .map(|n| n.as_bytes().to_vec())
        .collect();
    let mut trail = vec![ROOT];
    let mut links = 0;
    while let Some(name) = left.pop() {
        let dir = *trail.last().unwrap_or(&ROOT);
        match name.as_slice() {
            b"" | b"." => continue,
            b".." => {
                if trail.len() > 1 {
                    trail.pop();
                }
                continue;
            }
            _ => {}
        }
        let (ino, _) = fs
            .lookup(dir, &name)
            .map_err(|e| fs_error(path, e))?
            .ok_or_else(|| format!("{path}: not in the image"))?;
        let inode = fs.getattr(ino).map_err(|e| fs_error(path, e))?;
        if inode.mode & S_IFMT != S_IFLNK {
            trail.push(ino);
            continue;
        }
        links += 1;
        if links > 40 {
            return Err(format!("{path}: too many symbolic links"));
        }
        let target = fs.readlink(ino).map_err(|e| fs_error(path, e))?;
        if target.first() == Some(&b'/') {
            trail.truncate(1);
        }
        left.extend(target.split(|b| *b == b'/').rev().map(<[u8]>::to_vec));
    }
    Ok(*trail.last().unwrap_or(&ROOT))
}

/// The manifest of an image, if it has one.
pub fn manifest_of(image: &Path) -> Result<Option<Manifest>, String> {
    let disk = FileDisk::open(image, true)?;
    manifest::load(&disk).map_err(|e| format!("{}: the manifest: {e:?}", image.display()))
}

/// What `dump` wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dumped {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    /// Names of files that have another name already written.
    pub links: u64,
    pub bytes: u64,
}

/// Writes everything an image holds under `to`, a directory that does not
/// exist yet or is empty: files with their holes and their permissions,
/// directories, symbolic links as links, and the names that share a file
/// as hard links. Owners are not carried: on the host they would be
/// somebody else's.
///
/// The image is not trusted. Nothing is written outside `to`: a name is
/// one name, never a path, and nothing already there is written through.
#[cfg(unix)]
pub fn dump(fs: &mut Fs, to: &Path) -> Result<Dumped, String> {
    use std::os::unix::fs::PermissionsExt;
    let io = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    match std::fs::read_dir(to) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(format!("{}: not empty", to.display()));
            }
        }
        Err(_) => std::fs::create_dir(to).map_err(|e| io(to, e))?,
    }
    let mut done = Dumped::default();
    let mut first: HashMap<u32, PathBuf> = HashMap::new();
    // Directories to fill, and afterwards to give their permissions to: a
    // directory nobody may write to is filled first.
    let mut pending = vec![(ROOT, to.to_path_buf())];
    let mut made = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    while let Some((dir, host)) = pending.pop() {
        let mode = fs
            .getattr(dir)
            .map_err(|e| fs_error("a directory", e))?
            .mode;
        made.push((host.clone(), u32::from(mode & 0o7777)));
        let mut cookie = 0;
        loop {
            let entries = fs
                .readdir(dir, cookie, 256)
                .map_err(|e| fs_error(&host.display().to_string(), e))?;
            let Some(last) = entries.last() else {
                break;
            };
            cookie = last.next;
            for entry in &entries {
                let name = std::str::from_utf8(&entry.name).ok().filter(|n| {
                    !n.is_empty() && *n != "." && *n != ".." && !n.contains(['/', '\\', '\0'])
                });
                let Some(name) = name else {
                    return Err(format!(
                        "{}: a name that cannot be written here: {:?}",
                        host.display(),
                        String::from_utf8_lossy(&entry.name)
                    ));
                };
                let path = host.join(name);
                let what = path.display().to_string();
                let inode = fs.getattr(entry.ino).map_err(|e| fs_error(&what, e))?;
                match inode.mode & S_IFMT {
                    S_IFDIR => {
                        std::fs::create_dir(&path).map_err(|e| io(&path, e))?;
                        done.directories += 1;
                        pending.push((entry.ino, path));
                    }
                    S_IFLNK => {
                        let target = fs.readlink(entry.ino).map_err(|e| fs_error(&what, e))?;
                        let target = String::from_utf8(target)
                            .map_err(|_| format!("{what}: a link to a name that is not text"))?;
                        std::os::unix::fs::symlink(target, &path).map_err(|e| io(&path, e))?;
                        done.symlinks += 1;
                    }
                    S_IFREG => {
                        if let Some(other) = first.get(&entry.ino) {
                            std::fs::hard_link(other, &path).map_err(|e| io(&path, e))?;
                            done.links += 1;
                            continue;
                        }
                        // `create_new`: never through something that is there.
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&path)
                            .map_err(|e| io(&path, e))?;
                        let mut offset = 0;
                        while offset < inode.size {
                            let n = fs
                                .read(entry.ino, offset, &mut buf)
                                .map_err(|e| fs_error(&what, e))?;
                            if n == 0 {
                                break;
                            }
                            // Zeros stay a hole, as they may be in the image.
                            if buf[..n].iter().any(|b| *b != 0) {
                                file.seek(SeekFrom::Start(offset))
                                    .map_err(|e| io(&path, e))?;
                                file.write_all(&buf[..n]).map_err(|e| io(&path, e))?;
                            }
                            offset += n as u64;
                        }
                        file.set_len(inode.size).map_err(|e| io(&path, e))?;
                        file.set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_nanos(inode.mtime),
                        )
                        .map_err(|e| io(&path, e))?;
                        file.set_permissions(std::fs::Permissions::from_mode(u32::from(
                            inode.mode & 0o7777,
                        )))
                        .map_err(|e| io(&path, e))?;
                        done.files += 1;
                        done.bytes += inode.size;
                        if inode.nlink > 1 {
                            first.insert(entry.ino, path);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for (path, mode) in made.into_iter().rev() {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| io(&path, e))?;
    }
    Ok(done)
}

/// Mounts an image without changing it: a journal left by a crash is
/// replayed in memory.
pub fn open(image: &Path) -> Result<Fs, String> {
    let disk = Arc::new(FileDisk::open(image, true)?);
    if !Fs::probe(&*disk) {
        return Err(format!("{}: not a Burrow file system", image.display()));
    }
    Fs::mount(disk).map_err(|e| fs_error(&image.display().to_string(), e))
}

/// Finds the inode a path leads to, without following a final symlink.
pub fn resolve(fs: &mut Fs, path: &str) -> Result<u32, String> {
    let mut ino = ROOT;
    for name in path.split('/').filter(|n| !n.is_empty() && *n != ".") {
        ino = fs
            .lookup(ino, name.as_bytes())
            .map_err(|e| fs_error(path, e))?
            .ok_or_else(|| format!("{path}: no such file or directory"))?
            .0;
    }
    Ok(ino)
}

/// One line of a listing: type, permissions, size and name.
pub fn list(fs: &mut Fs, path: &str, out: &mut dyn Write) -> Result<(), String> {
    let dir = resolve(fs, path)?;
    let write = |e: std::io::Error| format!("writing the listing: {e}");
    let mut cookie = 0;
    loop {
        let entries = fs
            .readdir(dir, cookie, 256)
            .map_err(|e| fs_error(path, e))?;
        let Some(last) = entries.last() else {
            return Ok(());
        };
        cookie = last.next;
        for entry in &entries {
            let inode = fs.getattr(entry.ino).map_err(|e| fs_error(path, e))?;
            let kind = match inode.mode & S_IFMT {
                S_IFDIR => 'd',
                S_IFLNK => 'l',
                S_IFREG => '-',
                _ => '?',
            };
            let name = String::from_utf8_lossy(&entry.name);
            writeln!(
                out,
                "{kind}{:04o} {:>12} {name}",
                inode.mode & 0o7777,
                inode.size
            )
            .map_err(write)?;
        }
    }
}

/// Copies a file's contents to `out`.
pub fn cat(fs: &mut Fs, path: &str, out: &mut dyn Write) -> Result<(), String> {
    let ino = resolve(fs, path)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut offset = 0;
    loop {
        let n = fs
            .read(ino, offset, &mut buf)
            .map_err(|e| fs_error(path, e))?;
        if n == 0 {
            return Ok(());
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("writing {path}: {e}"))?;
        offset += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::random_uuid;

    #[test]
    fn a_random_uuid_is_version_4_and_not_repeated() {
        let a = random_uuid().unwrap();
        let b = random_uuid().unwrap();
        assert_eq!(a[6] >> 4, 4, "version");
        assert_eq!(a[8] >> 6, 0b10, "variant");
        assert_ne!(a, b);
    }
}

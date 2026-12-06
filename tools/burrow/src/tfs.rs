//! From TFS, the file system of the C kernel, to Burrow.
//!
//! `convert` copies everything a TFS image or volume holds into a new
//! Burrow image and then reads both again and compares them: the copy
//! is not said to be good before that. The source is opened for reading
//! and is never written, so it is still there, as it was, whatever
//! happens.
//!
//! What a TFS file system has and Burrow keeps: files with their holes,
//! directories, symbolic links, names that share a file, and the times
//! of access and change where the volume recorded them. TFS has no
//! owners or permissions: everything becomes `0:0` and `0755`, which is
//! what a program saw under the C kernel, that checked neither. The one
//! mark it has, `readonly`, which that kernel puts on the program it
//! runs, becomes `0555`.
//!
//! What is not carried is counted and named, never dropped in silence:
//! the names Unix sockets were bound to (nothing is behind them once the
//! machine stops) and extended attributes, which Burrow does not have. A
//! volume with extended attributes is refused unless the caller says
//! they may go.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};

use jk_core::burrow::SetAttr;
use jk_core::burrow::format::{BLOCK, NAME_MAX, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use jk_core::burrow::{FormatOptions, Fs};
use jk_core::manifest::{self, Manifest};
use jk_core::tfs::{self, Kind, Node, Source, Value, Volume, Written};

use super::{FileDisk, ROOT, SIZE_MIN, fs_error};

/// The most log of a TFS volume held in memory: a log is as long as
/// what was done to the volume since it was last compacted.
const LOG_LIMIT: u64 = 2 << 30;
/// Bytes copied or compared at a time.
const STEP: usize = 1 << 20;
/// A block of the image to be: zeros that fill one are left as a hole.
const HOLE: usize = 4096;

/// A range of a file as the bytes of a file system.
pub struct Part {
    file: Mutex<File>,
    start: u64,
    len: u64,
}

impl Source for Part {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), tfs::Unread> {
        use std::io::{Read, Seek, SeekFrom};
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(tfs::Unread);
        }
        let mut file = self.file.lock().map_err(|_| tfs::Unread)?;
        file.seek(SeekFrom::Start(self.start + offset))
            .and_then(|_| file.read_exact(buf))
            .map_err(|_| tfs::Unread)
    }

    fn len(&self) -> u64 {
        self.len
    }
}

/// Which file system of an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Which {
    /// The whole file if a file system starts it (a volume); the root
    /// partition otherwise (an image).
    #[default]
    Root,
    /// The partition the boot loader reads the kernel from.
    Boot,
}

fn tfs_error(path: &Path, e: tfs::Error) -> String {
    let path = path.display();
    match e {
        tfs::Error::Io => format!("{path}: cannot be read"),
        tfs::Error::NotTfs => format!("{path}: no TFS file system there"),
        tfs::Error::Version(v) => format!("{path}: TFS version {v}, which this tool does not read"),
        tfs::Error::TooLarge => format!(
            "{path}: its log is larger than {} GiB; boot it once with the C kernel, which compacts it",
            LOG_LIMIT >> 30
        ),
        tfs::Error::Corrupt(what) => format!("{path}: damaged: {what}"),
    }
}

/// Opens the TFS file system in `image`.
pub fn open(image: &Path, which: Which) -> Result<Volume<Part>, String> {
    use std::io::Read;
    let io = |e: std::io::Error| format!("{}: {e}", image.display());
    let mut file = File::open(image).map_err(io)?;
    let len = file.metadata().map_err(io)?.len();
    let mut first = [0u8; 512];
    let got = file.read(&mut first).map_err(io)?;
    let whole = got == first.len() && first.starts_with(b"NVMTFS");
    let (start, len) = match (which, whole) {
        (Which::Root, true) => (0, len),
        (Which::Boot, true) => {
            return Err(format!(
                "{}: a volume, with no boot partition",
                image.display()
            ));
        }
        (which, false) => {
            let (boot, root) = tfs::partitions(&first, len);
            match (which, boot, root) {
                (Which::Root, _, Some(root)) => root,
                (Which::Boot, Some(boot), _) => boot,
                (Which::Boot, None, _) => {
                    return Err(format!("{}: no boot partition", image.display()));
                }
                (Which::Root, _, None) => {
                    return Err(format!("{}: no TFS file system there", image.display()));
                }
            }
        }
    };
    let part = Part {
        file: Mutex::new(file),
        start,
        len,
    };
    Volume::open(part, LOG_LIMIT).map_err(|e| tfs_error(image, e))
}

/// One entry of a walk of a TFS volume.
pub struct Entry<'a> {
    /// The path from the root, with a leading `/`.
    pub path: String,
    pub name: &'a [u8],
    pub node: Node,
    pub kind: Kind,
    /// Another name of a file the walk already gave.
    pub again: bool,
}

/// Every entry of the volume, directories before what they hold, names
/// in order. A directory reached twice is an error: the format can say
/// it and no file system means it.
pub fn walk<'a, S: Source>(
    vol: &'a Volume<S>,
    mut each: impl FnMut(&Entry<'a>) -> Result<(), String>,
) -> Result<(), String> {
    let mut seen: HashSet<Node> = HashSet::from([vol.root()]);
    let mut stack = vec![(String::new(), vol.root())];
    while let Some((dir_path, dir)) = stack.pop() {
        // Pushed in reverse, so that they are walked in order.
        let mut inside = Vec::new();
        for (name, node) in vol.children(dir) {
            let path = format!("{dir_path}/{}", String::from_utf8_lossy(name));
            let kind = vol.kind(node);
            let again = !seen.insert(node);
            if again && kind == Kind::Directory {
                return Err(format!("{path}: a directory with two places in the tree"));
            }
            each(&Entry {
                path: path.clone(),
                name,
                node,
                kind,
                again,
            })?;
            if kind == Kind::Directory {
                inside.push((path, node));
            }
        }
        stack.extend(inside.into_iter().rev());
    }
    Ok(())
}

/// `tfs ls`: every entry with its kind and size.
pub fn list(image: &Path, which: Which, out: &mut dyn std::io::Write) -> Result<(), String> {
    let vol = open(image, which)?;
    let write = |e: std::io::Error| format!("writing the listing: {e}");
    walk(&vol, |entry| {
        let (kind, size) = match entry.kind {
            Kind::Directory => ('d', 0),
            Kind::File => ('-', vol.size(entry.node)),
            Kind::Symlink => (
                'l',
                vol.link_target(entry.node).map_or(0, |t| t.len() as u64),
            ),
            Kind::Socket => ('s', 0),
        };
        // What else the file carries, by name.
        let others: String = vol
            .others(entry.node)
            .iter()
            .map(|(name, _)| format!(" +{}", String::from_utf8_lossy(name)))
            .collect();
        writeln!(out, "{kind} {size:>12} {}{others}", entry.path).map_err(write)
    })
}

/// `tfs info`: what the volume says of itself, and the settings of the
/// image in the root.
pub fn info(image: &Path, which: Which, out: &mut dyn std::io::Write) -> Result<(), String> {
    let vol = open(image, which)?;
    let hex: String = vol.uuid.iter().map(|b| format!("{b:02x}")).collect();
    let text = format!(
        "label:    {}\nuuid:     {hex}\nversion:  {}\nsize:     {} blocks of 512 bytes\nlog:      {} KiB\nmanifest: {}\n",
        String::from_utf8_lossy(&vol.label),
        vol.version,
        Source::len(vol_source(&vol)) / tfs::BLOCK,
        vol.log_bytes >> 10,
        vol.manifest(),
    );
    out.write_all(text.as_bytes())
        .map_err(|e| format!("writing: {e}"))
}

fn vol_source(vol: &Volume<Part>) -> &Part {
    vol.source()
}

/// How a conversion is made.
#[derive(Debug, Clone, Default)]
pub struct Convert {
    pub which: Which,
    /// Bytes of the new image; `None` is the size of the source, or
    /// more if what it holds needs more in Burrow.
    pub size: Option<u64>,
    /// Extended attributes may be left behind.
    pub drop_attributes: bool,
}

/// What a conversion carried, and what it did not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Converted {
    pub size: u64,
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    /// Names beyond the first of files with several.
    pub links: u64,
    pub bytes: u64,
    /// Paths of socket names left out.
    pub sockets: Vec<String>,
    /// Paths of files whose extended attributes were left out.
    pub attributes: Vec<String>,
    /// The program the image runs, if it is an image and not a volume.
    pub program: Option<String>,
    /// Settings of the image the new kernel has no place for, by name.
    pub settings: Vec<String>,
}

/// What a C kernel image says it runs, as the new kernel reads it: the
/// program, its arguments after the first (which is its name), its
/// environment and the directory it starts in. `None` for a volume. The
/// second value names every other setting: they told the C kernel things
/// the new one is told another way or not at all, and whoever converts
/// should know which.
pub fn settings<S: Source>(vol: &Volume<S>) -> Result<(Option<Manifest>, Vec<String>), String> {
    let text = |what: &str, value: &Value| match value {
        Value::Bytes(bytes) => {
            String::from_utf8(bytes.clone()).map_err(|_| format!("the image's {what} is not text"))
        }
        Value::Int {
            negative,
            magnitude,
        } => Ok(format!("{}{magnitude}", if *negative { "-" } else { "" })),
        Value::Null => Ok(String::new()),
        Value::Tuple(_) | Value::Vector(_) => Err(format!("the image's {what} is not a string")),
    };
    let mut m = Manifest::default();
    let mut left = Vec::new();
    for (name, value) in vol.others(vol.root()) {
        match name {
            b"program" => m.program = Some(text("program", value)?),
            b"cwd" => m.cwd = Some(text("cwd", value)?),
            b"arguments" => {
                let mut args = Vec::new();
                match value {
                    Value::Vector(id) => {
                        for v in vol.elements(*id) {
                            args.push(text("arguments", v)?);
                        }
                    }
                    Value::Tuple(id) => {
                        // Written as a tuple of positions: in their order,
                        // which is not the order of their names.
                        let mut numbered = Vec::new();
                        for (at, v) in vol.entries(*id) {
                            let at: u32 = std::str::from_utf8(at)
                                .ok()
                                .and_then(|n| n.parse().ok())
                                .ok_or("the image's arguments are not numbered")?;
                            numbered.push((at, text("arguments", v)?));
                        }
                        numbered.sort_unstable_by_key(|(at, _)| *at);
                        args.extend(numbered.into_iter().map(|(_, v)| v));
                    }
                    _ => return Err("the image's arguments are not a list".into()),
                }
                // The first is the name the program is called by.
                m.args = args.into_iter().skip(1).collect();
            }
            b"environment" => {
                let Value::Tuple(id) = value else {
                    return Err("the image's environment is not a set of variables".into());
                };
                for (key, v) in vol.entries(*id) {
                    let key = std::str::from_utf8(key).map_err(
                        |_| "a variable of the image's environment has a name that is not text",
                    )?;
                    m.env.push(format!("{key}={}", text("environment", v)?));
                }
            }
            other => left.push(String::from_utf8_lossy(other).into_owned()),
        }
    }
    if m.program.is_none() {
        // A volume, or settings with nothing to apply them to.
        if m != Manifest::default() {
            left.push("arguments, environment or cwd without a program".into());
        }
        return Ok((None, left));
    }
    m.encode()
        .map_err(|e| format!("the image's settings do not fit a manifest: {e:?}"))?;
    Ok((Some(m), left))
}

/// A file's bytes, in order, as pieces that hold data: what is between
/// two of them, or after the last up to the size, is a hole.
fn pieces<S: Source>(
    vol: &Volume<S>,
    path: &str,
    file: Node,
    mut each: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let size = vol.size(file);
    let damaged = |e: tfs::Error| match e {
        tfs::Error::Io => format!("{path}: cannot be read"),
        tfs::Error::Corrupt(what) => format!("{path}: damaged: {what}"),
        e => format!("{path}: {e:?}"),
    };
    let mut buf = vec![0u8; STEP];
    for extent in vol.extents(file).map_err(damaged)? {
        let start = extent.file_block * tfs::BLOCK;
        if start >= size || extent.state == Written::None {
            continue;
        }
        // What an extent holds past the size is not the file's.
        let len = (extent.blocks * tfs::BLOCK).min(size - start);
        let mut done = 0;
        while done < len {
            let step = (len - done).min(STEP as u64) as usize;
            vol.read_extent(&extent, done, &mut buf[..step])
                .map_err(damaged)?;
            // Zeros are a hole as well written as not, and the C kernel
            // writes them: a file it was asked to leave a hole in has
            // one extent from end to end. Block by block of the image
            // to be, so the hole is one there.
            let at = start + done;
            let mut from = 0;
            while from < step {
                let block = |i: usize| (i + HOLE - (at as usize + i) % HOLE).min(step);
                let zero = |i: usize| buf[i..block(i)].iter().all(|b| *b == 0);
                if zero(from) {
                    from = block(from);
                    continue;
                }
                let mut to = block(from);
                while to < step && !zero(to) {
                    to = block(to);
                }
                each(at + from as u64, &buf[from..to])?;
                from = to;
            }
            done += step as u64;
        }
    }
    Ok(())
}

fn check_name(path: &str, name: &[u8]) -> Result<(), String> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(format!("{path}: a name no path can say"));
    }
    if name.len() > NAME_MAX {
        return Err(format!("{path}: a name longer than {NAME_MAX} bytes"));
    }
    Ok(())
}

struct Copier<'a> {
    vol: &'a Volume<Part>,
    fs: Fs,
    /// The inode each node became.
    inodes: HashMap<Node, u32>,
    /// Times to set once nothing more changes a directory.
    times: Vec<(u32, u64, u64)>,
    done: Converted,
}

impl Copier<'_> {
    fn copy(&mut self, drop_attributes: bool) -> Result<(), String> {
        let vol = self.vol;
        self.inodes.insert(vol.root(), ROOT);
        let (atime, mtime) = vol.times(vol.root());
        self.times
            .push((ROOT, atime.unwrap_or(0), mtime.unwrap_or(0)));
        let mut parents: HashMap<String, u32> = HashMap::from([(String::new(), ROOT)]);
        walk(vol, |entry| {
            check_name(&entry.path, entry.name)?;
            let parent = &entry.path[..entry.path.len() - entry.name_len() - 1];
            let dir = *parents
                .get(parent)
                .ok_or_else(|| format!("{}: its directory was not made", entry.path))?;
            let what = entry.path.as_str();
            let (atime, mtime) = vol.times(entry.node);
            let (atime, mtime) = (atime.unwrap_or(0), mtime.unwrap_or(0));
            if !vol.others(entry.node).is_empty() && !entry.again {
                if !drop_attributes {
                    return Err(format!(
                        "{what}: has extended attributes, which Burrow does not keep (--drop-attributes converts without them)"
                    ));
                }
                self.done.attributes.push(entry.path.clone());
            }
            match entry.kind {
                Kind::Socket => self.done.sockets.push(entry.path.clone()),
                Kind::Directory => {
                    let ino = self
                        .fs
                        .create(dir, entry.name, S_IFDIR | 0o755, 0, 0, 0, mtime)
                        .map_err(|e| fs_error(what, e))?;
                    parents.insert(entry.path.clone(), ino);
                    self.inodes.insert(entry.node, ino);
                    self.times.push((ino, atime, mtime));
                    self.done.directories += 1;
                }
                Kind::Symlink => {
                    if entry.again {
                        return Err(format!(
                            "{what}: a link with two names, which Burrow does not keep"
                        ));
                    }
                    let target = vol.link_target(entry.node).unwrap_or_default();
                    let created = self.fs.symlink(dir, entry.name, target, 0, 0, mtime);
                    created.map_err(|e| fs_error(what, e))?;
                    let ino = self
                        .fs
                        .lookup(dir, entry.name)
                        .map_err(|e| fs_error(what, e))?
                        .ok_or_else(|| format!("{what}: not there after it was made"))?
                        .0;
                    self.inodes.insert(entry.node, ino);
                    self.times.push((ino, atime, mtime));
                    self.done.symlinks += 1;
                }
                Kind::File if entry.again => {
                    let ino = self.inodes[&entry.node];
                    self.fs
                        .link(ino, dir, entry.name, mtime)
                        .map_err(|e| fs_error(what, e))?;
                    self.done.links += 1;
                }
                Kind::File => {
                    // A file marked read-only is one without the bits
                    // that let it be written.
                    let mode = if vol.read_only(entry.node) {
                        0o555
                    } else {
                        0o755
                    };
                    let ino = self
                        .fs
                        .create(dir, entry.name, S_IFREG | mode, 0, 0, 0, mtime)
                        .map_err(|e| fs_error(what, e))?;
                    let fs = &mut self.fs;
                    pieces(vol, what, entry.node, |offset, data| {
                        fs.write(ino, offset, data, mtime)
                            .map_err(|e| fs_error(what, e))
                    })?;
                    let size = vol.size(entry.node);
                    self.fs
                        .truncate(ino, size, mtime)
                        .map_err(|e| fs_error(what, e))?;
                    self.inodes.insert(entry.node, ino);
                    self.times.push((ino, atime, mtime));
                    self.done.files += 1;
                    self.done.bytes += size;
                }
            }
            Ok(())
        })?;
        // Making an entry changes the time of its directory: the times
        // the volume had go on last.
        for (ino, atime, mtime) in std::mem::take(&mut self.times) {
            let attr = SetAttr {
                atime: Some(atime),
                mtime: Some(mtime),
                ..SetAttr::default()
            };
            self.fs
                .setattr(ino, &attr, mtime)
                .map_err(|e| fs_error("setting the times", e))?;
        }
        Ok(())
    }
}

impl Entry<'_> {
    /// The length of the name as the path has it, which is not the
    /// name's when it is not UTF-8.
    fn name_len(&self) -> usize {
        String::from_utf8_lossy(self.name).len()
    }
}

/// Reads the new image and the volume again and compares all of it:
/// every name, kind, size, byte, link and time.
fn verify(vol: &Volume<Part>, image: &Path) -> Result<(), String> {
    let mut fs = super::open(image)?;
    fs.check()
        .map_err(|e| format!("the new image does not check: {e:?}"))?;
    let differs = |path: &str, what: &str| format!("{path}: the copy differs: {what}");
    let mut inodes: HashMap<Node, u32> = HashMap::from([(vol.root(), ROOT)]);
    let mut parents: HashMap<String, u32> = HashMap::from([(String::new(), ROOT)]);
    // Entries each directory must have, to find what the copy has more.
    let mut expected: HashMap<u32, u64> = HashMap::from([(ROOT, 0)]);
    let mut buf = vec![0u8; STEP];
    walk(vol, |entry| {
        let path = entry.path.as_str();
        let parent = &entry.path[..entry.path.len() - entry.name_len() - 1];
        let dir = parents[parent];
        if entry.kind == Kind::Socket {
            return Ok(());
        }
        *expected.entry(dir).or_default() += 1;
        let (ino, _) = fs
            .lookup(dir, entry.name)
            .map_err(|e| fs_error(path, e))?
            .ok_or_else(|| differs(path, "it is not there"))?;
        let inode = fs.getattr(ino).map_err(|e| fs_error(path, e))?;
        if entry.again {
            return if inodes.get(&entry.node) == Some(&ino) {
                Ok(())
            } else {
                Err(differs(path, "it is not the same file as its other name"))
            };
        }
        if inodes.insert(entry.node, ino).is_some() {
            return Err(differs(path, "two files became one"));
        }
        let (atime, mtime) = vol.times(entry.node);
        if (inode.atime, inode.mtime) != (atime.unwrap_or(0), mtime.unwrap_or(0)) {
            return Err(differs(path, "its times"));
        }
        match entry.kind {
            Kind::Socket => {}
            Kind::Directory => {
                if inode.mode & S_IFMT != S_IFDIR {
                    return Err(differs(path, "it is not a directory"));
                }
                parents.insert(entry.path.clone(), ino);
                expected.insert(ino, 0);
            }
            Kind::Symlink => {
                let target = fs.readlink(ino).map_err(|e| fs_error(path, e))?;
                if inode.mode & S_IFMT != S_IFLNK
                    || Some(&target[..]) != vol.link_target(entry.node)
                {
                    return Err(differs(path, "where the link leads"));
                }
            }
            Kind::File => {
                let size = vol.size(entry.node);
                if inode.mode & S_IFMT != S_IFREG || inode.size != size {
                    return Err(differs(path, "its size"));
                }
                if (inode.mode & 0o222 == 0) != vol.read_only(entry.node) {
                    return Err(differs(path, "whether it may be written"));
                }
                // Every byte of the copy, against the source's pieces
                // and zeros between them.
                let mut at = 0u64;
                let mut zeros = |fs: &mut Fs, from: u64, to: u64| -> Result<(), String> {
                    let mut pos = from;
                    while pos < to {
                        let step = (to - pos).min(STEP as u64) as usize;
                        let n = fs
                            .read(ino, pos, &mut buf[..step])
                            .map_err(|e| fs_error(path, e))?;
                        if n != step || buf[..step].iter().any(|b| *b != 0) {
                            return Err(differs(path, &format!("a hole at byte {pos}")));
                        }
                        pos += step as u64;
                    }
                    Ok(())
                };
                let mut copy = vec![0u8; STEP];
                pieces(vol, path, entry.node, |offset, data| {
                    zeros(&mut fs, at, offset)?;
                    let n = fs
                        .read(ino, offset, &mut copy[..data.len()])
                        .map_err(|e| fs_error(path, e))?;
                    if n != data.len() || copy[..n] != *data {
                        return Err(differs(path, &format!("its bytes from {offset}")));
                    }
                    at = offset + data.len() as u64;
                    Ok(())
                })?;
                zeros(&mut fs, at, size)?;
            }
        }
        Ok(())
    })?;
    // Nothing in the copy that the volume does not have.
    for (dir, want) in expected {
        let (mut cookie, mut have) = (0, 0u64);
        loop {
            let entries = fs
                .readdir(dir, cookie, 256)
                .map_err(|e| fs_error("listing the copy", e))?;
            let Some(last) = entries.last() else { break };
            cookie = last.next;
            have += entries
                .iter()
                .filter(|e| e.name != b"." && e.name != b"..")
                .count() as u64;
        }
        if have != want {
            return Err(format!(
                "the copy differs: a directory holds {have} entries where the volume has {want}"
            ));
        }
    }
    Ok(())
}

/// Converts the TFS file system in `source` into a new Burrow image at
/// `image`, and verifies the copy. The label and the UUID are kept, so
/// that what finds the volume by either still does.
pub fn convert(source: &Path, image: &Path, how: &Convert) -> Result<Converted, String> {
    let vol = open(source, how.which)?;
    if vol.label.len() > 32 {
        return Err("the label is longer than 32 bytes".into());
    }
    let mut label = [0u8; 32];
    label[..vol.label.len()].copy_from_slice(&vol.label);
    let fixed = how.size.is_some();
    let mut size = how
        .size
        .unwrap_or_else(|| Source::len(vol.source()).next_multiple_of(1 << 20))
        .max(SIZE_MIN);
    if !size.is_multiple_of(BLOCK as u64) {
        return Err(format!("the size must be a multiple of {BLOCK} bytes"));
    }
    for _ in 0..12 {
        let disk = Arc::new(FileDisk::create(image, size)?);
        let options = FormatOptions {
            label,
            uuid: vol.uuid,
            now_ns: 0,
            ..FormatOptions::default()
        };
        Fs::format(&*disk, &options).map_err(|e| fs_error("formatting", e))?;
        let fs = Fs::mount(disk).map_err(|e| fs_error("mounting the new image", e))?;
        let mut copier = Copier {
            vol: &vol,
            fs,
            inodes: HashMap::new(),
            times: Vec::new(),
            done: Converted::default(),
        };
        let copied = copier.copy(how.drop_attributes).and_then(|()| {
            let Copier { fs, mut done, .. } = copier;
            fs.unmount().map_err(|e| fs_error("writing the image", e))?;
            done.size = size;
            Ok(done)
        });
        let copied = copied.and_then(|mut done| {
            verify(&vol, image)?;
            // The settings last: the files are known good by now.
            let (manifest, left) = settings(&vol)?;
            if let Some(m) = &manifest {
                let disk = FileDisk::open(image, false)?;
                manifest::store(&disk, Some(m))
                    .map_err(|e| format!("writing the manifest: {e:?}"))?;
            }
            done.program = manifest.and_then(|m| m.program);
            done.settings = left;
            Ok(done)
        });
        match copied {
            Ok(done) => return Ok(done),
            // Burrow may need more room than TFS did for the same
            // files: grow and start again rather than leave half.
            Err(e) if !fixed && e.ends_with("the image is full") => {
                size += (size / 4).next_multiple_of(1 << 20);
            }
            Err(e) => {
                let _ = std::fs::remove_file(image);
                return Err(e);
            }
        }
    }
    let _ = std::fs::remove_file(image);
    Err("the contents do not fit an image of any size tried".into())
}

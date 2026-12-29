//! Tests of the file system against a model, and against the crash bench.
//!
//! The model is the simplest thing that behaves like a file system: a map
//! from paths to contents. A random workload is applied to both, and they
//! must agree: while running, after a clean remount, and (the point of the
//! whole exercise) after a crash at any instant, where the file system
//! must come back as the model was at some commit no older than the last
//! one that returned.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::format::*;
use super::{FormatOptions, Fs, FsError, Run, SetAttr, Unlinked};
use crate::block::crash::{Fault, MemDisk, Policy, Recorder, explore, report};
use crate::block::{BlockDevice, IoError, SECTOR};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Dir,
    File { data: Vec<u8>, links: u32 },
    Link(Vec<u8>),
}

/// A file system as a user sees it: every path and what is there.
type Dump = BTreeMap<Vec<u8>, Item>;

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_vec()
    } else {
        [dir, b"/", name].concat()
    }
}

fn dump(fs: &mut Fs) -> Result<Dump, FsError> {
    let mut out = Dump::new();
    let mut queue = vec![(Vec::new(), ROOT_INODE)];
    while let Some((path, dir)) = queue.pop() {
        let mut cookie = 0;
        loop {
            let entries = fs.readdir(dir, cookie, 7)?;
            let Some(last) = entries.last() else { break };
            cookie = last.next;
            for entry in entries {
                let inode = fs.getattr(entry.ino)?;
                let path = join(&path, &entry.name);
                let item = match inode.kind() {
                    S_IFDIR => {
                        assert_eq!(fs.parent(entry.ino)?, dir);
                        queue.push((path.clone(), entry.ino));
                        Item::Dir
                    }
                    S_IFLNK => Item::Link(fs.readlink(entry.ino)?),
                    _ => {
                        let mut data = vec![0u8; inode.size as usize + 10];
                        let n = fs.read(entry.ino, 0, &mut data)?;
                        assert_eq!(n as u64, inode.size, "a read stops at the end of the file");
                        data.truncate(n);
                        Item::File {
                            data,
                            links: inode.nlink,
                        }
                    }
                };
                assert!(out.insert(path, item).is_none(), "a path is listed once");
            }
        }
    }
    Ok(out)
}

/// The model: paths to file numbers, and file numbers to contents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Model {
    dirs: BTreeMap<Vec<u8>, ()>,
    files: BTreeMap<Vec<u8>, u32>,
    links: BTreeMap<Vec<u8>, Vec<u8>>,
    contents: BTreeMap<u32, Vec<u8>>,
    next: u32,
}

impl Model {
    fn dump(&self) -> Dump {
        let mut out = Dump::new();
        for path in self.dirs.keys() {
            out.insert(path.clone(), Item::Dir);
        }
        for (path, target) in &self.links {
            out.insert(path.clone(), Item::Link(target.clone()));
        }
        for (path, id) in &self.files {
            let links = self.files.values().filter(|other| *other == id).count() as u32;
            out.insert(
                path.clone(),
                Item::File {
                    data: self.contents[id].clone(),
                    links,
                },
            );
        }
        out
    }

    fn exists(&self, path: &[u8]) -> bool {
        self.dirs.contains_key(path)
            || self.files.contains_key(path)
            || self.links.contains_key(path)
    }

    fn dir_is_empty(&self, dir: &[u8]) -> bool {
        let prefix = [dir, b"/"].concat();
        !self.dump().keys().any(|p| p.starts_with(&prefix))
    }

    fn remove_file(&mut self, path: &[u8]) {
        let id = self.files.remove(path).expect("the file is in the model");
        if !self.files.values().any(|other| *other == id) {
            self.contents.remove(&id);
        }
    }

    /// Moves `from` and everything below it to `to`.
    fn rename(&mut self, from: &[u8], to: &[u8]) {
        fn moved<T: Clone>(map: &mut BTreeMap<Vec<u8>, T>, from: &[u8], to: &[u8]) {
            let prefix = [from, b"/"].concat();
            let keys: Vec<Vec<u8>> = map
                .keys()
                .filter(|k| *k == from || k.starts_with(&prefix))
                .cloned()
                .collect();
            for key in keys {
                let value = map.remove(&key).expect("the key was just listed");
                map.insert([to, &key[from.len()..]].concat(), value);
            }
        }
        moved(&mut self.dirs, from, to);
        moved(&mut self.files, from, to);
        moved(&mut self.links, from, to);
    }
}

fn resolve(fs: &mut Fs, path: &[u8]) -> u32 {
    let mut ino = ROOT_INODE;
    for name in path.split(|b| *b == b'/').filter(|n| !n.is_empty()) {
        ino = fs
            .lookup(ino, name)
            .unwrap()
            .unwrap_or_else(|| panic!("{} exists", String::from_utf8_lossy(path)))
            .0;
    }
    ino
}

fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|b| *b == b'/') {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (b"", path),
    }
}

fn new_fs(dev: &Arc<dyn BlockDevice>) -> Fs {
    Fs::format(
        &**dev,
        &FormatOptions {
            uuid: [7; 16],
            now_ns: 1,
            ..FormatOptions::default()
        },
    )
    .unwrap();
    Fs::mount(dev.clone()).unwrap()
}

/// A file system and its model, driven by the same random operations.
struct Workload {
    fs: Fs,
    model: Model,
    rng: Rng,
    now: u64,
    /// Whether the last name of a file is followed at once by `release`,
    /// as when nothing has it open.
    release: bool,
    /// The device, when writes go through a cache as the kernel's do:
    /// see [`Workload::write_cached`].
    cached: Option<Arc<dyn BlockDevice>>,
    /// Files with writes the cache has not written back, by model id.
    pending: BTreeMap<u32, Pending>,
}

/// What a page cache holds of one file between a write and its writeback.
struct Pending {
    ino: u32,
    /// The file as the application sees it: the pages come from here.
    shadow: Vec<u8>,
    /// Where each dirty page goes: logical block to device block.
    at: BTreeMap<u32, u64>,
    /// The runs reserved for this file and not part of it yet.
    runs: Vec<Run>,
}

impl Workload {
    fn new(fs: Fs, seed: u64) -> Self {
        Self {
            fs,
            model: Model::default(),
            rng: Rng(seed),
            now: 1000,
            release: true,
            cached: None,
            pending: BTreeMap::new(),
        }
    }

    fn pick<T: Clone>(&mut self, map: &BTreeMap<Vec<u8>, T>) -> Option<Vec<u8>> {
        if map.is_empty() {
            return None;
        }
        let at = self.rng.below(map.len());
        map.keys().nth(at).cloned()
    }

    fn pick_dir(&mut self) -> Vec<u8> {
        let dirs = self.model.dirs.clone();
        if self.rng.below(3) == 0 {
            Vec::new()
        } else {
            self.pick(&dirs).unwrap_or_default()
        }
    }

    fn fresh_path(&mut self) -> Vec<u8> {
        let dir = self.pick_dir();
        // Names of several lengths, so directory records of several sizes.
        let len = 1 + self.rng.below(40);
        let name: Vec<u8> = (0..len).map(|_| b'a' + self.rng.below(26) as u8).collect();
        join(&dir, &name)
    }

    fn unlinked(&mut self, gone: Unlinked) {
        if gone.last && self.release {
            self.fs.release(gone.ino).unwrap();
        }
    }

    /// Applies one random operation to both. Operations the model says
    /// must fail are checked to fail.
    fn step(&mut self) {
        self.now += 1;
        let now = self.now;
        let roll = self.rng.below(100);
        if self.cached.is_some() {
            // While a file has pages to write back, nothing renames,
            // cuts or removes: what a cache does then is the kernel's
            // business. One file is written back instead.
            if roll >= 58 && !self.pending.is_empty() {
                let at = self.rng.below(self.pending.len());
                let id = *self.pending.keys().nth(at).unwrap();
                self.write_back(id);
                return;
            }
            if (30..58).contains(&roll) {
                self.write_cached();
                return;
            }
        }
        match roll {
            0..12 => {
                let path = self.fresh_path();
                let (dir, name) = split(&path);
                let parent = resolve(&mut self.fs, dir);
                let made = self.fs.create(parent, name, S_IFDIR | 0o755, 0, 0, 0, now);
                if self.model.exists(&path) {
                    assert_eq!(made, Err(FsError::Exists));
                } else {
                    made.unwrap();
                    self.model.dirs.insert(path, ());
                }
            }
            12..30 => {
                let path = self.fresh_path();
                let (dir, name) = split(&path);
                let parent = resolve(&mut self.fs, dir);
                let made = self.fs.create(parent, name, S_IFREG | 0o644, 1, 2, 0, now);
                if self.model.exists(&path) {
                    assert_eq!(made, Err(FsError::Exists));
                } else {
                    made.unwrap();
                    self.model.files.insert(path, self.model.next);
                    self.model.contents.insert(self.model.next, Vec::new());
                    self.model.next += 1;
                }
            }
            30..58 => {
                // Write at the end, past the end (leaving a hole), or into
                // a hole or over the file's unwritten tail. Never over
                // data that a commit may have promised: an overwrite in
                // place is not atomic, and has its own test.
                let files = self.model.files.clone();
                let Some(path) = self.pick(&files) else {
                    return;
                };
                let id = self.model.files[&path];
                let old = self.model.contents[&id].len();
                let offset = match self.rng.below(4) {
                    0 => old + self.rng.below(3 * BLOCK),
                    _ => old,
                };
                let len = match self.rng.below(5) {
                    0 => 1 + self.rng.below(10),
                    1 => BLOCK * (1 + self.rng.below(3)),
                    2 => 1 + self.rng.below(6 * BLOCK),
                    _ => 1 + self.rng.below(BLOCK + 200),
                };
                let data = self.rng.bytes(len);
                let ino = resolve(&mut self.fs, &path);
                self.fs.write(ino, offset as u64, &data, now).unwrap();
                let content = self.model.contents.get_mut(&id).unwrap();
                content.resize(offset, 0);
                content.extend_from_slice(&data);
            }
            58..66 => {
                let files = self.model.files.clone();
                let Some(path) = self.pick(&files) else {
                    return;
                };
                let id = self.model.files[&path];
                let old = self.model.contents[&id].len();
                let size = if self.rng.below(3) == 0 {
                    old + self.rng.below(2 * BLOCK)
                } else {
                    self.rng.below(old + 1)
                };
                let ino = resolve(&mut self.fs, &path);
                self.fs.truncate(ino, size as u64, now).unwrap();
                self.model.contents.get_mut(&id).unwrap().resize(size, 0);
            }
            66..76 => {
                let files = self.model.files.clone();
                let Some(path) = self.pick(&files) else {
                    return;
                };
                let (dir, name) = split(&path);
                let parent = resolve(&mut self.fs, dir);
                assert_eq!(
                    self.fs.unlink(parent, name, true, now),
                    Err(FsError::NotDir)
                );
                let gone = self.fs.unlink(parent, name, false, now).unwrap();
                self.model.remove_file(&path);
                assert_eq!(
                    gone.last,
                    !self
                        .model
                        .contents
                        .contains_key(&self.model.files.get(&path).copied().unwrap_or(u32::MAX))
                        && !self
                            .model
                            .files
                            .values()
                            .any(|id| Some(id) == files.get(&path))
                );
                self.unlinked(gone);
            }
            76..81 => {
                let dirs = self.model.dirs.clone();
                let Some(path) = self.pick(&dirs) else { return };
                let (dir, name) = split(&path);
                let parent = resolve(&mut self.fs, dir);
                assert_eq!(
                    self.fs.unlink(parent, name, false, now),
                    Err(FsError::IsDir)
                );
                let removed = self.fs.unlink(parent, name, true, now);
                if self.model.dir_is_empty(&path) {
                    self.unlinked(removed.unwrap());
                    self.model.dirs.remove(&path);
                } else {
                    assert_eq!(removed, Err(FsError::NotEmpty));
                }
            }
            81..86 => {
                let files = self.model.files.clone();
                let Some(path) = self.pick(&files) else {
                    return;
                };
                let new = self.fresh_path();
                let (dir, name) = split(&new);
                let parent = resolve(&mut self.fs, dir);
                let ino = resolve(&mut self.fs, &path);
                let linked = self.fs.link(ino, parent, name, now);
                if self.model.exists(&new) {
                    assert_eq!(linked, Err(FsError::Exists));
                } else {
                    linked.unwrap();
                    self.model.files.insert(new, self.model.files[&path]);
                }
            }
            86..90 => {
                let path = self.fresh_path();
                let (dir, name) = split(&path);
                let parent = resolve(&mut self.fs, dir);
                // Short targets live in the inode, long ones in a block.
                let len = if self.rng.below(2) == 0 {
                    1 + self.rng.below(100)
                } else {
                    153 + self.rng.below(2000)
                };
                let target: Vec<u8> = (0..len).map(|_| b'a' + self.rng.below(26) as u8).collect();
                let made = self.fs.symlink(parent, name, &target, 0, 0, now);
                if self.model.exists(&path) {
                    assert_eq!(made, Err(FsError::Exists));
                } else {
                    made.unwrap();
                    self.model.links.insert(path, target);
                }
            }
            _ => self.rename(),
        }
    }

    /// A write as the kernel's cache makes it: the blocks are placed
    /// now, the data stays in memory, and the file does not change until
    /// [`Workload::write_back`]. A write refused for lack of room changes
    /// nothing.
    fn write_cached(&mut self) -> bool {
        let files = self.model.files.clone();
        let Some(path) = self.pick(&files) else {
            return true;
        };
        let id = self.model.files[&path];
        let ino = resolve(&mut self.fs, &path);
        let mut pending = self.pending.remove(&id).unwrap_or_else(|| Pending {
            ino,
            shadow: self.model.contents[&id].clone(),
            at: BTreeMap::new(),
            runs: Vec::new(),
        });
        let old = pending.shadow.len();
        let offset = match self.rng.below(4) {
            0 => old + self.rng.below(3 * BLOCK),
            _ => old,
        };
        let len = match self.rng.below(5) {
            0 => 1 + self.rng.below(10),
            1 => BLOCK * (1 + self.rng.below(3)),
            2 => 1 + self.rng.below(6 * BLOCK),
            _ => 1 + self.rng.below(BLOCK + 200),
        };
        let data = self.rng.bytes(len);
        let first = (offset / BLOCK) as u32;
        let last = ((offset + len - 1) / BLOCK) as u32;
        let mut placed: Vec<Run> = Vec::new();
        let mut room = true;
        // The block the file ended in, if the file has it, is written
        // whole: what follows the old end in it must be zeros on disk
        // before the file grows over it.
        let end_block = (old / BLOCK) as u32;
        if !old.is_multiple_of(BLOCK) && end_block < first && !pending.at.contains_key(&end_block) {
            match self.fs.place(ino, end_block, 1, None) {
                Ok(runs) if runs[0].new => self.fs.unplace(&runs),
                Ok(runs) => placed.extend(runs),
                Err(e) => {
                    assert_eq!(e, FsError::NoSpace);
                    room = false;
                }
            }
        }
        // Each stretch of blocks that has no place yet gets one.
        let mut block = first;
        while room && block <= last {
            if pending.at.contains_key(&block) {
                block += 1;
                continue;
            }
            let mut count = 1;
            while block + count <= last && !pending.at.contains_key(&(block + count)) {
                count += 1;
            }
            match self.fs.place(ino, block, count, None) {
                Ok(runs) => placed.extend(runs),
                Err(e) => {
                    assert_eq!(e, FsError::NoSpace);
                    room = false;
                }
            }
            block += count;
        }
        if room {
            for run in placed {
                for i in 0..run.len {
                    let before = pending
                        .at
                        .insert(run.block + i, run.physical + u64::from(i));
                    assert_eq!(before, None, "a block was placed twice");
                }
                if run.new {
                    pending.runs.push(run);
                }
            }
            pending.shadow.resize(offset, 0);
            pending.shadow.extend_from_slice(&data);
        } else {
            self.fs.unplace(&placed);
        }
        if !pending.at.is_empty() {
            self.pending.insert(id, pending);
        }
        room
    }

    /// Writes back the pages of one file: the data, in place, and then
    /// the transaction that makes it the file's.
    fn write_back(&mut self, id: u32) {
        let dev = self
            .cached
            .clone()
            .expect("only a cached workload has pages");
        let pending = self.pending.remove(&id).unwrap();
        self.fs.settle_cut(pending.ino).unwrap();
        let pages: Vec<(u32, u64, Vec<u8>)> = pending
            .at
            .iter()
            .map(|(block, physical)| {
                let mut page = vec![0u8; BLOCK];
                let from = *block as usize * BLOCK;
                let upto = pending.shadow.len().min(from + BLOCK);
                page[..upto - from].copy_from_slice(&pending.shadow[from..upto]);
                (*block, *physical, page)
            })
            .collect();
        self.fs
            .before_write(
                pending.ino,
                pages
                    .iter()
                    .map(|(_, physical, page)| (*physical, &page[..])),
            )
            .unwrap();
        for (_, physical, page) in &pages {
            dev.write(physical * BLOCK_SECTORS, page).unwrap();
        }
        // The block the file now ends in, if it was among those written.
        let end = ((pending.shadow.len().max(1) - 1) / BLOCK) as u32;
        let last = pages
            .iter()
            .find(|(block, _, _)| *block == end)
            .map(|(_, _, page)| &page[..]);
        self.fs
            .written(
                pending.ino,
                &pending.runs,
                pending.shadow.len() as u64,
                self.now,
                last,
            )
            .unwrap();
        self.model.contents.insert(id, pending.shadow);
    }

    fn write_back_all(&mut self) {
        while let Some(id) = self.pending.keys().next().copied() {
            self.write_back(id);
        }
    }

    fn rename(&mut self) {
        let all: BTreeMap<Vec<u8>, ()> = self.model.dump().into_keys().map(|k| (k, ())).collect();
        let Some(from) = self.pick(&all) else { return };
        // Half the time onto something that exists.
        let to = if self.rng.below(2) == 0 {
            self.pick(&all).unwrap()
        } else {
            self.fresh_path()
        };
        let (from_dir, from_name) = split(&from);
        let (to_dir, to_name) = split(&to);
        let from_parent = resolve(&mut self.fs, from_dir);
        let to_parent = resolve(&mut self.fs, to_dir);
        let result = self
            .fs
            .rename(from_parent, from_name, to_parent, to_name, self.now);

        let from_is_dir = self.model.dirs.contains_key(&from);
        let inside = to.starts_with(&[&from[..], b"/"].concat());
        let same_file = self
            .model
            .files
            .get(&from)
            .is_some_and(|id| self.model.files.get(&to) == Some(id));
        if from == to || same_file {
            assert_eq!(result, Ok(None));
        } else if from_is_dir && inside {
            assert_eq!(result, Err(FsError::Invalid));
        } else if self.model.exists(&to) {
            let to_is_dir = self.model.dirs.contains_key(&to);
            match (from_is_dir, to_is_dir) {
                (false, true) => assert_eq!(result, Err(FsError::IsDir)),
                (true, false) => assert_eq!(result, Err(FsError::NotDir)),
                (true, true) if !self.model.dir_is_empty(&to) => {
                    assert_eq!(result, Err(FsError::NotEmpty))
                }
                _ => {
                    let replaced = result.unwrap().expect("something was replaced");
                    if to_is_dir {
                        self.model.dirs.remove(&to);
                    } else if self.model.links.remove(&to).is_none() {
                        self.model.remove_file(&to);
                    }
                    self.unlinked(replaced);
                    self.model.rename(&from, &to);
                }
            }
        } else {
            assert_eq!(result, Ok(None));
            self.model.rename(&from, &to);
        }
    }

    fn agree(&mut self) {
        assert_eq!(dump(&mut self.fs).unwrap(), self.model.dump());
    }
}

fn mem(blocks: u64) -> Arc<dyn BlockDevice> {
    Arc::new(MemDisk::new(blocks * BLOCK_SECTORS))
}

/// Removing names next to each other leaves one free record, whichever
/// order they go in, so a longer name fits where they were instead of
/// growing the directory.
#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn room_freed_by_neighbours_in_a_directory_holds_a_longer_name() {
    let dev = mem(512);
    let mut fs = new_fs(&dev);
    let dir = fs
        .create(ROOT_INODE, b"d", S_IFDIR | 0o755, 0, 0, 0, 1)
        .unwrap();
    // Records of 16 bytes that fill the first block but for 8 bytes.
    let name = |i: usize| format!("name-{i:03}").into_bytes();
    let count = (BLOCK - DIR_HEADER) / dirent_size(8);
    for i in 0..count {
        fs.create(dir, &name(i), S_IFREG | 0o644, 0, 0, 0, 2)
            .unwrap();
    }
    assert_eq!(fs.getattr(dir).unwrap().size, BLOCK as u64);
    // Of the first three the last to go has free records after it only;
    // of the other three, before it only; of the last three, both.
    for i in [101, 102, 100, 200, 201, 202, 30, 32, 31] {
        let gone = fs.unlink(dir, &name(i), false, 3).unwrap();
        fs.release(gone.ino).unwrap();
        fs.check().unwrap();
    }
    // A name that goes on its own leaves less room than the block already
    // had, and the block is still known to have the larger.
    let gone = fs.unlink(dir, &name(5), false, 3).unwrap();
    fs.release(gone.ino).unwrap();
    let third = [b'z'; 40];
    fs.create(dir, &third, S_IFREG | 0o644, 0, 0, 0, 4).unwrap();
    assert_eq!(fs.getattr(dir).unwrap().size, BLOCK as u64);
    fs.create(dir, &name(5), S_IFREG | 0o644, 0, 0, 0, 4)
        .unwrap();
    fs.check().unwrap();
    let long = [b'x'; 40];
    assert_eq!(dirent_size(long.len()), 3 * dirent_size(8));
    let other = [b'y'; 40];
    fs.create(dir, &long, S_IFREG | 0o644, 0, 0, 0, 4).unwrap();
    fs.create(dir, &other, S_IFREG | 0o644, 0, 0, 0, 4).unwrap();
    assert_eq!(fs.getattr(dir).unwrap().size, BLOCK as u64);
    // And nothing more fits: the next name takes a second block.
    fs.create(dir, &long[..39], S_IFREG | 0o644, 0, 0, 0, 5)
        .unwrap();
    assert_eq!(fs.getattr(dir).unwrap().size, 2 * BLOCK as u64);

    fs.sync().unwrap();
    drop(fs);
    let mut fs = Fs::mount(dev).unwrap();
    fs.check().unwrap();
    assert!(fs.lookup(dir, &long).unwrap().is_some());
    assert!(fs.lookup(dir, &other).unwrap().is_some());
    assert!(fs.lookup(dir, &name(99)).unwrap().is_some());
    assert!(fs.lookup(dir, &name(103)).unwrap().is_some());
    for i in [100, 101, 102, 200, 201, 202] {
        assert!(fs.lookup(dir, &name(i)).unwrap().is_none());
    }
}

#[test]
fn a_new_file_system_is_empty_and_consistent() {
    let dev = mem(512);
    let mut fs = new_fs(&dev);
    assert_eq!(dump(&mut fs).unwrap(), Dump::new());
    let report = fs.check().unwrap();
    assert_eq!(
        (report.files, report.directories, report.data_blocks),
        (0, 1, 0)
    );
    let stats = fs.stats();
    assert_eq!(stats.free_blocks, report.free_blocks);
    assert_eq!(
        stats.blocks,
        512 - 68,
        "everything after the bitmap and a 64-block journal"
    );
    assert!(Fs::probe(&*dev));
    assert!(!Fs::probe(&MemDisk::new(64)));
}

/// `burrow info` printed the inodes in use as the total less the free
/// ones, and panicked on a converted image: the total was not the free
/// ones and those in use.
#[test]
fn the_inodes_in_use_are_the_total_less_the_free() {
    let dev = mem(512);
    let mut fs = new_fs(&dev);
    let in_use = |fs: &Fs| {
        let stats = fs.stats();
        assert!(stats.free_inodes <= stats.inodes, "{stats:?}");
        stats.inodes - stats.free_inodes
    };
    // The root directory.
    assert_eq!(in_use(&fs), 1);
    let names: Vec<String> = (0..120).map(|i| format!("f{i}")).collect();
    for (made, name) in names.iter().enumerate() {
        fs.create(ROOT_INODE, name.as_bytes(), S_IFREG | 0o644, 0, 0, 0, 1)
            .unwrap();
        assert_eq!(in_use(&fs), made as u64 + 2);
    }
    // Few files and many inodes made: what a conversion leaves.
    for name in &names {
        let gone = fs.unlink(ROOT_INODE, name.as_bytes(), false, 2).unwrap();
        fs.release(gone.ino).unwrap();
    }
    assert_eq!(in_use(&fs), 1);
}

#[test]
fn a_device_too_small_is_refused() {
    assert_eq!(
        Fs::format(&MemDisk::new(80 * BLOCK_SECTORS), &FormatOptions::default()),
        Err(FsError::NoSpace)
    );
    assert_eq!(
        Fs::format(&MemDisk::new(0), &FormatOptions::default()),
        Err(FsError::NoSpace)
    );
}

#[test]
fn files_keep_what_was_written_through_a_remount() {
    let dev = mem(1024);
    let mut fs = new_fs(&dev);
    let dir = fs
        .create(ROOT_INODE, b"etc", S_IFDIR | 0o700, 5, 6, 0, 10)
        .unwrap();
    let file = fs
        .create(dir, b"hosts", S_IFREG | 0o640, 5, 6, 0, 11)
        .unwrap();
    let text = b"127.0.0.1 localhost\n".repeat(1000);
    fs.write(file, 0, &text, 12).unwrap();
    // A hole of a few blocks, then more.
    fs.write(file, 100_000, b"tail", 13).unwrap();
    fs.unmount().unwrap();

    let mut fs = Fs::mount(dev).unwrap();
    assert_eq!(fs.lookup(ROOT_INODE, b"etc").unwrap(), Some((dir, 4)));
    assert_eq!(fs.lookup(dir, b"hosts").unwrap(), Some((file, 8)));
    assert_eq!(fs.lookup(dir, b"nothing").unwrap(), None);
    let attr = fs.getattr(file).unwrap();
    assert_eq!(
        (attr.mode, attr.uid, attr.gid, attr.size, attr.mtime),
        (S_IFREG | 0o640, 5, 6, 100_004, 13)
    );
    assert_eq!(
        attr.blocks, 6,
        "five blocks of text and one for the tail: the hole takes none"
    );
    let mut back = vec![0u8; 100_004];
    assert_eq!(fs.read(file, 0, &mut back).unwrap(), 100_004);
    assert_eq!(&back[..text.len()], &text[..]);
    assert!(
        back[text.len()..100_000].iter().all(|b| *b == 0),
        "a hole reads as zeros"
    );
    assert_eq!(&back[100_000..], b"tail");
    assert_eq!(fs.read(file, 100_004, &mut back).unwrap(), 0);
    assert_eq!(fs.getattr(dir).unwrap().nlink, 2);
    assert_eq!(fs.getattr(ROOT_INODE).unwrap().nlink, 3);
    fs.check().unwrap();
}

#[test]
fn a_file_written_in_order_is_one_extent() {
    let dev = mem(4096);
    let mut fs = new_fs(&dev);
    let file = fs
        .create(ROOT_INODE, b"log", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    let chunk = vec![0xabu8; 3 * BLOCK + 17];
    let mut size = 0u64;
    for _ in 0..200 {
        fs.write(file, size, &chunk, 2).unwrap();
        size += chunk.len() as u64;
    }
    let extents = fs.extents(file).unwrap();
    assert_eq!(extents.len(), 1, "{extents:?}");
    assert_eq!(u64::from(extents[0].2), size.div_ceil(BLOCK as u64));
    fs.sync().unwrap();
    fs.check().unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_fragmented_file_grows_a_tree_and_gives_it_back() {
    let dev = mem(8192);
    let mut fs = new_fs(&dev);
    let file = fs
        .create(ROOT_INODE, b"sparse", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    let free = fs.stats().free_blocks;
    // Every other block, backwards: no two extents can join, and each
    // insert lands at the front of the tree.
    let blocks = 2000u64;
    for i in (0..blocks).rev() {
        fs.write(file, i * 2 * BLOCK as u64, &[i as u8; BLOCK], 2)
            .unwrap();
    }
    assert_eq!(fs.extents(file).unwrap().len(), blocks as usize);
    fs.sync().unwrap();
    let report = fs.check().unwrap();
    assert_eq!(report.data_blocks, blocks);
    assert!(
        report.meta_blocks > 8,
        "the extents no longer fit the inode: {report:?}"
    );
    let mut block = [0u8; BLOCK];
    for i in [0, 1, 999, 1999] {
        fs.read(file, i * 2 * BLOCK as u64, &mut block).unwrap();
        assert_eq!(block, [i as u8; BLOCK]);
        fs.read(file, (i * 2 + 1) * BLOCK as u64, &mut block)
            .unwrap();
        assert!(i == blocks - 1 || block == [0u8; BLOCK]);
    }
    // Cut in the middle of the tree, then to nothing.
    fs.truncate(file, 1001 * 2 * BLOCK as u64 + 5, 3).unwrap();
    fs.sync().unwrap();
    assert_eq!(fs.check().unwrap().data_blocks, 1002);
    fs.truncate(file, 0, 4).unwrap();
    fs.sync().unwrap();
    fs.checkpoint().unwrap();
    assert_eq!(fs.check().unwrap().data_blocks, 0);
    assert_eq!(
        fs.stats().free_blocks,
        free,
        "every block of the tree came back"
    );
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_large_directory_is_searched_listed_and_emptied() {
    let dev = mem(4096);
    let mut fs = new_fs(&dev);
    let dir = fs
        .create(ROOT_INODE, b"node_modules", S_IFDIR | 0o755, 0, 0, 0, 1)
        .unwrap();
    let name = |i: u32| format!("package-{i:05}-{}", "x".repeat((i % 50) as usize)).into_bytes();
    let count = 3000;
    for i in 0..count {
        fs.create(dir, &name(i), S_IFREG | 0o644, 0, 0, 0, 2)
            .unwrap();
    }
    fs.sync().unwrap();
    fs.shrink();
    for i in [0, 1, 1500, 2999] {
        assert!(fs.lookup(dir, &name(i)).unwrap().is_some());
    }
    assert_eq!(
        fs.create(dir, &name(7), S_IFREG | 0o644, 0, 0, 0, 2),
        Err(FsError::Exists)
    );
    // A listing in small pieces sees every name once.
    let mut seen = alloc::collections::BTreeSet::new();
    let mut cookie = 0;
    loop {
        let page = fs.readdir(dir, cookie, 13).unwrap();
        let Some(last) = page.last() else { break };
        cookie = last.next;
        for entry in page {
            assert!(seen.insert(entry.name));
        }
    }
    assert_eq!(seen.len(), count as usize);
    // Remove two thirds; the room is used again before the directory grows.
    let size = fs.getattr(dir).unwrap().size;
    for i in (0..count).filter(|i| i % 3 != 0) {
        let gone = fs.unlink(dir, &name(i), false, 3).unwrap();
        fs.release(gone.ino).unwrap();
    }
    for i in 0..count / 2 {
        fs.create(
            dir,
            format!("again-{i}").as_bytes(),
            S_IFREG | 0o644,
            0,
            0,
            0,
            4,
        )
        .unwrap();
    }
    assert_eq!(fs.getattr(dir).unwrap().size, size);
    assert_eq!(
        fs.unlink(ROOT_INODE, b"node_modules", true, 5),
        Err(FsError::NotEmpty)
    );
    fs.sync().unwrap();
    fs.check().unwrap();
}

#[test]
fn names_are_validated() {
    let dev = mem(512);
    let mut fs = new_fs(&dev);
    for bad in [&b""[..], b".", b"..", b"a/b", b"nul\0"] {
        assert_eq!(
            fs.create(ROOT_INODE, bad, S_IFREG | 0o644, 0, 0, 0, 1),
            Err(FsError::Invalid),
            "{bad:?}"
        );
    }
    assert_eq!(
        fs.create(ROOT_INODE, &[b'x'; 256], S_IFREG, 0, 0, 0, 1),
        Err(FsError::NameTooLong)
    );
    let long = fs
        .create(ROOT_INODE, &[b'x'; 255], S_IFREG, 0, 0, 0, 1)
        .unwrap();
    assert_eq!(
        fs.lookup(ROOT_INODE, &[b'x'; 255]).unwrap(),
        Some((long, 8))
    );
    assert_eq!(
        fs.create(long, b"a", S_IFREG, 0, 0, 0, 1),
        Err(FsError::NotDir)
    );
    assert_eq!(
        fs.create(ROOT_INODE, b"weird", 0o644, 0, 0, 0, 1),
        Err(FsError::Invalid),
        "a mode with no type"
    );
    assert_eq!(fs.getattr(9999), Err(FsError::NotFound));
    assert_eq!(fs.getattr(0), Err(FsError::NotFound));
    assert_eq!(
        fs.getattr(1),
        Err(FsError::NotFound),
        "the inode file is not a file anyone opens"
    );
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_random_workload_matches_the_model() {
    for seed in 1..=soak(6) {
        let dev = mem(2048);
        let mut work = Workload::new(new_fs(&dev), seed);
        for step in 0..600 {
            work.step();
            if step % 37 == 0 {
                work.fs.sync().unwrap();
            }
            if step % 150 == 149 {
                work.agree();
                work.fs.sync().unwrap();
                work.fs
                    .check()
                    .unwrap_or_else(|e| panic!("seed {seed}, step {step}: {e:?}"));
            }
            if step % 300 == 299 {
                // A clean remount, and one with every cache dropped.
                let Workload {
                    fs,
                    model,
                    rng,
                    now,
                    release,
                    cached,
                    pending,
                } = work;
                fs.unmount().unwrap();
                work = Workload {
                    fs: Fs::mount(dev.clone()).unwrap(),
                    model,
                    rng,
                    now,
                    release,
                    cached,
                    pending,
                };
                work.agree();
                work.fs.shrink();
            }
        }
        work.agree();
    }
}

/// Runs a workload on a recorder, syncing now and then. Returns the model
/// after each operation (index 0: the empty file system); each sync
/// leaves a mark with the index of the state it promised.
///
/// The file system may also commit on its own between two syncs (it does
/// when a transaction grows large, and before it zeros the cut end of a
/// file), so what a crash leaves is the model after *some* operation, not
/// only after one that was followed by a sync.
fn recorded(
    seed: u64,
    blocks: u64,
    steps: usize,
    release: bool,
    cached: bool,
) -> (Arc<Recorder>, Vec<Dump>) {
    let formatted = MemDisk::new(blocks * BLOCK_SECTORS);
    Fs::format(
        &formatted,
        &FormatOptions {
            uuid: [seed as u8; 16],
            ..FormatOptions::default()
        },
    )
    .unwrap();
    let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut work = Workload::new(Fs::mount(dev.clone()).unwrap(), seed);
    work.release = release;
    work.cached = cached.then_some(dev);
    let mut snapshots = vec![Dump::new()];
    for step in 0..steps {
        work.step();
        snapshots.push(work.model.dump());
        // Syncs at uneven intervals, and now and then a checkpoint, so
        // crashes fall inside each of them.
        if work.rng.below(9) == 0 || step == steps - 1 {
            work.fs.sync().unwrap();
            recorder.mark(snapshots.len() as u64 - 1);
            if work.rng.below(4) == 0 {
                work.fs.checkpoint().unwrap();
            }
        }
    }
    (recorder, snapshots)
}

/// The state the last sync before a crash promised, and the one the next
/// sync in the log promises: what a crash leaves is between the two.
fn promise(ops: &[crate::block::crash::Op], marks: &[u64]) -> (usize, usize) {
    let promised = marks.last().copied().unwrap_or(0);
    let later = ops.iter().filter_map(|op| match op {
        crate::block::crash::Op::Mark(mark) if *mark > promised => Some(*mark),
        _ => None,
    });
    (promised as usize, later.min().unwrap_or(promised) as usize)
}

/// Mounts a disk a crash left and checks it: consistent, and equal to the
/// model at a state from `promised` (the last one a sync promised) to
/// `newest` (the one the next sync, if the machine had lived, would have).
fn recovers_to_a_commit(
    disk: MemDisk,
    promised: usize,
    newest: usize,
    snapshots: &[Dump],
) -> Result<(), String> {
    let dev: Arc<dyn BlockDevice> = Arc::new(disk);
    let mut fs = Fs::mount(dev.clone()).map_err(|e| format!("mount: {e:?}"))?;
    fs.check().map_err(|e| format!("check: {e:?}"))?;
    let found = dump(&mut fs).map_err(|e| format!("walk: {e:?}"))?;
    if !(promised..=newest).any(|i| snapshots[i] == found) {
        let near = &snapshots[promised];
        let missing: Vec<_> = near
            .keys()
            .filter(|k| !found.contains_key(*k))
            .map(|k| String::from_utf8_lossy(k).into_owned())
            .collect();
        let changed: Vec<_> = near
            .iter()
            .filter(|(k, v)| found.get(*k).is_some_and(|f| f != *v))
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        return Err(format!(
            "the file system is at no state from {promised} to {newest}; against state {promised}: missing {missing:?}, different {changed:?}, {} paths found, {} expected",
            found.len(),
            near.len()
        ));
    }
    // A recovered file system keeps working, and recovery is complete:
    // a second mount finds nothing left to do.
    let probe = fs
        .create(ROOT_INODE, b"after the crash", S_IFREG | 0o644, 0, 0, 0, 1)
        .map_err(|e| format!("create: {e:?}"))?;
    fs.write(probe, 0, &[1; 5000], 2)
        .map_err(|e| format!("write: {e:?}"))?;
    fs.unmount().map_err(|e| format!("unmount: {e:?}"))?;
    let mut again = Fs::mount(dev).map_err(|e| format!("second mount: {e:?}"))?;
    again.check().map_err(|e| format!("second check: {e:?}"))?;
    Ok(())
}

/// How many seeds a randomized test runs: `default`, or what
/// `BURROW_SOAK` says for a longer hunt than the suite has time for.
fn soak(default: u64) -> u64 {
    std::env::var("BURROW_SOAK")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn crash_everywhere(seed: u64, steps: usize, release: bool, policy: &Policy) {
    crash_everywhere_with(seed, steps, release, false, policy)
}

fn crash_everywhere_with(seed: u64, steps: usize, release: bool, cached: bool, policy: &Policy) {
    let (recorder, snapshots) = recorded(seed, 384, steps, release, cached);
    let ops = recorder.ops();
    let stats = explore(recorder.base(), &ops, policy, |crash, disk| {
        let (promised, newest) = promise(&ops, crash.marks);
        recovers_to_a_commit(disk, promised, newest, &snapshots)
    })
    .unwrap_or_else(|failure| panic!("seed {seed}: {}", report(&failure, &ops)));
    assert!(stats.states > ops.len(), "seed {seed}: {stats:?}");
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_crash_at_any_instant_leaves_a_commit() {
    let policy = Policy {
        exhaustive: 4,
        samples: 6,
        torn: 3,
        seed: 11,
    };
    // Seed 7 found a journal filled to its last block being taken for an
    // empty one; seeds 13 and 23 (of a longer run) found writes after a
    // truncation to the middle of a block reaching the disk before the
    // truncation was durable; seed 64 found a torn block of inodes
    // passing the transaction's checksum when that was a CRC-32C.
    for seed in 1..=soak(24) {
        crash_everywhere(seed, 160, true, &policy);
    }
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_crash_at_any_instant_of_cached_writes_leaves_a_commit() {
    // Writes go the way the kernel's page cache sends them: blocks placed
    // at the write, data written in place later, then the transaction
    // that maps it. A file changes only when its pages are written back,
    // so a crash must leave each file as some writeback left it, with
    // commits and checkpoints falling between the three steps.
    let policy = Policy {
        exhaustive: 4,
        samples: 6,
        torn: 3,
        seed: 17,
    };
    for seed in 1..=soak(16) {
        crash_everywhere_with(seed, 200, true, true, &policy);
    }
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn cached_writes_match_the_model() {
    for seed in 1..=soak(6) {
        let dev = mem(2048);
        let mut work = Workload::new(new_fs(&dev), seed);
        work.cached = Some(dev.clone());
        for step in 0..800 {
            work.step();
            if step % 37 == 0 {
                work.fs.sync().unwrap();
            }
            if step % 200 == 199 {
                work.write_back_all();
                work.agree();
                work.fs.sync().unwrap();
                work.fs
                    .check()
                    .unwrap_or_else(|e| panic!("seed {seed}, step {step}: {e:?}"));
            }
        }
        work.write_back_all();
        work.agree();
        let Workload { fs, model, .. } = work;
        fs.unmount().unwrap();
        let mut fs = Fs::mount(dev).unwrap();
        assert_eq!(dump(&mut fs).unwrap(), model.dump(), "seed {seed}");
        fs.check().unwrap();
    }
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_write_the_cache_accepted_fits_when_it_is_written_back() {
    // The disk fills while nothing has been written back. Every write
    // that was accepted must then reach the disk: a full disk is an
    // error at the write, never at the writeback.
    for seed in 1..=soak(8) {
        let dev = mem(200);
        let mut work = Workload::new(new_fs(&dev), seed);
        work.cached = Some(dev.clone());
        for name in 0..12u8 {
            let path = vec![b'a' + name];
            work.fs
                .create(ROOT_INODE, &path, S_IFREG | 0o644, 0, 0, 0, 1)
                .unwrap();
            work.model.files.insert(path, work.model.next);
            work.model.contents.insert(work.model.next, Vec::new());
            work.model.next += 1;
        }
        let mut refused = 0;
        let mut accepted = 0;
        while refused < 40 {
            if work.write_cached() {
                accepted += 1;
            } else {
                refused += 1;
            }
        }
        assert!(accepted > 20, "seed {seed}: {accepted} writes fitted");
        // Other changes still find room for their metadata.
        work.fs
            .create(ROOT_INODE, b"late", S_IFDIR | 0o755, 0, 0, 0, 2)
            .unwrap();
        work.model.dirs.insert(b"late".to_vec(), ());
        work.write_back_all();
        work.agree();
        work.fs.sync().unwrap();
        work.fs.check().unwrap();
        // With everything given back or mapped, nothing is held.
        let free = work.fs.stats().free_blocks;
        let Workload { fs, model, .. } = work;
        fs.unmount().unwrap();
        let mut fs = Fs::mount(dev).unwrap();
        assert_eq!(fs.stats().free_blocks, free, "seed {seed}");
        assert_eq!(dump(&mut fs).unwrap(), model.dump(), "seed {seed}");
    }
}

#[test]
fn placed_blocks_cut_before_they_are_written_go_back() {
    let dev = mem(256);
    let mut fs = new_fs(&dev);
    let file = fs
        .create(ROOT_INODE, b"f", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    fs.write(file, 0, &[1; 2 * BLOCK], 2).unwrap();
    let free = fs.stats().free_blocks;
    // Blocks 0 and 1 are the file's; 2 to 9 are reserved now.
    let mut runs = fs.place(file, 0, 10, None).unwrap();
    assert_eq!(runs.iter().map(|r| r.len).sum::<u32>(), 10);
    assert!(!runs[0].new && runs[0].len == 2 && runs[1].new);
    assert_eq!(fs.stats().free_blocks, free - 8);
    assert_eq!(fs.locate(file, 0, 10).unwrap(), vec![runs[0]]);
    // Cut at block 5: three reserved blocks stay.
    fs.unplace_from(&mut runs, 5);
    assert_eq!(runs.iter().map(|r| r.len).sum::<u32>(), 5);
    assert_eq!(fs.stats().free_blocks, free - 3);
    let page = vec![7u8; BLOCK];
    for run in runs.iter().filter(|r| r.new) {
        for i in 0..u64::from(run.len) {
            dev.write((run.physical + i) * BLOCK_SECTORS, &page)
                .unwrap();
        }
    }
    fs.written(file, &runs, 5 * BLOCK as u64, 3, None).unwrap();
    let located = fs.locate(file, 0, 100).unwrap();
    assert_eq!(located.iter().map(|r| r.len).sum::<u32>(), 5);
    // A hole in the middle is skipped, not the end of the answer.
    fs.write(file, 8 * BLOCK as u64, &[2; BLOCK], 4).unwrap();
    let located = fs.locate(file, 0, 100).unwrap();
    assert_eq!(located.last().map(|r| (r.block, r.len)), Some((8, 1)));
    // Cut at the start of everything reserved: all of it goes back, and
    // what the runs held back with it.
    let before = fs.stats().free_blocks;
    let mut runs = fs.place(file, 5, 3, None).unwrap();
    fs.unplace_from(&mut runs, 0);
    assert!(runs.is_empty());
    assert_eq!(fs.stats().free_blocks, before);
    let mut content = vec![0u8; 9 * BLOCK];
    assert_eq!(fs.read(file, 0, &mut content).unwrap(), 9 * BLOCK);
    assert!(content[..2 * BLOCK].iter().all(|b| *b == 1));
    assert!(content[2 * BLOCK..5 * BLOCK].iter().all(|b| *b == 7));
    assert!(content[5 * BLOCK..8 * BLOCK].iter().all(|b| *b == 0));
    fs.sync().unwrap();
    fs.check().unwrap();
}

/// Writes block `block` of `file` as a cache does.
fn put(fs: &mut Fs, dev: &Arc<dyn BlockDevice>, file: u32, block: u32) -> Result<(), FsError> {
    let runs = fs.place(file, block, 1, None)?;
    let page = vec![block as u8; BLOCK];
    dev.write(runs[0].physical * BLOCK_SECTORS, &page).unwrap();
    let size = (u64::from(block) + 1) * BLOCK as u64;
    fs.written(file, &runs, size, 9, None)
}

#[test]
fn space_that_was_promised_is_there_when_the_disk_is_full() {
    let dev = mem(1024);
    let mut fs = new_fs(&dev);
    let mut make = |name: &[u8]| {
        fs.create(ROOT_INODE, name, S_IFREG | 0o644, 0, 0, 0, 1)
            .unwrap()
    };
    let (file, other) = (make(b"f"), make(b"other"));
    assert_eq!(fs.promise(file, 0, 5000), Err(FsError::NoSpace));
    assert_eq!((fs.held, fs.promised(file)), (0, 0));
    fs.promise(file, 0, 300).unwrap();
    // Twice is once.
    let held = fs.held;
    fs.promise(file, 100, 200).unwrap();
    assert_eq!((fs.held, fs.promised(file)), (held, 300));
    // Somebody else fills the disk.
    let mut n = 0;
    while put(&mut fs, &dev, other, n).is_ok() {
        n += 1;
    }
    assert!(n > 200, "{n} blocks were left for others");
    assert_eq!(fs.promise(other, 0, 1000), Err(FsError::NoSpace));
    // Every other block first, so that each is an extent of its own.
    for block in (0..300).step_by(2).chain((1..300).step_by(2)) {
        put(&mut fs, &dev, file, block).unwrap_or_else(|e| panic!("block {block}: {e:?}"));
    }
    assert_eq!((fs.held, fs.promised(file)), (0, 0), "all of it was used");
    fs.sync().unwrap();
    fs.check().unwrap();
    let mut b = vec![0u8; BLOCK];
    fs.read(file, 299 * BLOCK as u64, &mut b).unwrap();
    assert!(b.iter().all(|x| *x == 299u32 as u8));
}

#[test]
fn a_promise_ends_with_the_file_or_with_what_is_cut_of_it() {
    let dev = mem(1024);
    let mut fs = new_fs(&dev);
    let file = fs
        .create(ROOT_INODE, b"f", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    fs.write(file, 10 * BLOCK as u64, &[1; BLOCK], 2).unwrap();
    // The block the file has needs nothing set aside.
    fs.promise(file, 0, 100).unwrap();
    assert_eq!(fs.promised(file), 99);
    fs.unpromise(file, 50);
    assert_eq!(fs.promised(file), 49);
    // A write that asks for more than there is leaves the promise as it was.
    let held = fs.held;
    assert_eq!(fs.place(file, 0, 5000, None), Err(FsError::NoSpace));
    assert!((50..=held).contains(&fs.held));
    assert_eq!(fs.promised(file), 49);
    let gone = fs.unlink(ROOT_INODE, b"f", false, 3).unwrap();
    assert!(gone.last);
    fs.release(file).unwrap();
    assert_eq!(fs.held, 0);
    fs.sync().unwrap();
    fs.check().unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_crash_with_files_removed_but_not_released_leaves_a_commit() {
    // Nothing calls `release`: every removed file is still "open" when
    // the machine dies, and the next mount must free it.
    let policy = Policy {
        exhaustive: 2,
        samples: 4,
        torn: 1,
        seed: 5,
    };
    crash_everywhere(21, 80, false, &policy);
}

#[test]
fn removed_files_left_open_are_freed_by_the_next_mount() {
    let dev = mem(1024);
    let mut fs = new_fs(&dev);
    let free = fs.stats().free_blocks;
    let dir = fs
        .create(ROOT_INODE, b"tmp", S_IFDIR | 0o755, 0, 0, 0, 1)
        .unwrap();
    let file = fs
        .create(dir, b"scratch", S_IFREG | 0o600, 0, 0, 0, 1)
        .unwrap();
    fs.write(file, 0, &vec![9u8; 50 * BLOCK], 2).unwrap();
    assert_eq!(
        fs.unlink(dir, b"scratch", false, 3).unwrap(),
        Unlinked {
            ino: file,
            last: true
        }
    );
    assert!(fs.unlink(ROOT_INODE, b"tmp", true, 3).unwrap().last);
    // Still readable through the inode, as an open file would be.
    let mut back = [0u8; 10];
    assert_eq!(fs.read(file, 0, &mut back).unwrap(), 10);
    assert_eq!(
        fs.create(dir, b"late", S_IFREG, 0, 0, 0, 4),
        Err(FsError::NotFound),
        "a removed directory takes no names"
    );
    fs.sync().unwrap();
    assert!(fs.stats().free_blocks < free - 50);
    drop(fs);

    let mut fs = Fs::mount(dev).unwrap();
    assert_eq!(fs.getattr(file), Err(FsError::NotFound));
    assert_eq!(
        fs.stats().free_blocks + 1,
        free,
        "all but the inode file's growth came back"
    );
    fs.check().unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn what_sync_returned_survives_and_an_overwrite_is_old_or_new_by_sector() {
    let formatted = MemDisk::new(256 * BLOCK_SECTORS);
    Fs::format(&formatted, &FormatOptions::default()).unwrap();
    let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = Fs::mount(dev).unwrap();
    let file = fs
        .create(ROOT_INODE, b"db", S_IFREG | 0o600, 0, 0, 0, 1)
        .unwrap();
    let old = vec![0x11u8; 4 * BLOCK];
    fs.write(file, 0, &old, 2).unwrap();
    fs.sync().unwrap();
    recorder.mark(1);
    let new = vec![0x22u8; 2 * BLOCK];
    fs.write(file, BLOCK as u64, &new, 3).unwrap();
    fs.sync().unwrap();
    recorder.mark(2);

    let ops = recorder.ops();
    let mut mixed = 0;
    explore(
        recorder.base(),
        &ops,
        &Policy {
            torn: 8,
            ..Policy::default()
        },
        |crash, disk| {
            let mut fs = Fs::mount(Arc::new(disk)).map_err(|e| format!("mount: {e:?}"))?;
            fs.check().map_err(|e| format!("check: {e:?}"))?;
            let Some((ino, _)) = fs.lookup(ROOT_INODE, b"db").map_err(|e| format!("{e:?}"))? else {
                return if crash.marks.is_empty() {
                    Ok(())
                } else {
                    Err(String::from("the file is gone"))
                };
            };
            let mut data = vec![0u8; 4 * BLOCK];
            let n = fs.read(ino, 0, &mut data).map_err(|e| format!("{e:?}"))?;
            if crash.marks.is_empty() {
                // Not promised yet: the file is empty or whole, never partial.
                return if n == 0 || (n == data.len() && data == old) {
                    Ok(())
                } else {
                    Err(format!("{n} bytes of an unpromised file"))
                };
            }
            if n != data.len()
                || data[..BLOCK] != old[..BLOCK]
                || data[3 * BLOCK..] != old[3 * BLOCK..]
            {
                return Err(String::from("data outside the overwrite changed"));
            }
            let middle = &data[BLOCK..3 * BLOCK];
            if crash.marks.contains(&2) && middle != new {
                return Err(String::from("an overwrite that sync promised is not there"));
            }
            for sector in middle.chunks(SECTOR) {
                if sector != [0x11; SECTOR] && sector != [0x22; SECTOR] {
                    return Err(String::from("a sector is neither old nor new"));
                }
            }
            mixed += usize::from(middle != new && middle != &old[..2 * BLOCK]);
            Ok(())
        },
    )
    .unwrap_or_else(|failure| panic!("{}", report(&failure, &ops)));
    assert!(mixed > 0, "the bench did tear the overwrite");
}

/// What a cache does to one block of a file: says what it is about to
/// write, writes it, and (unless only bytes the file already had change)
/// records the new size.
fn page_out(
    fs: &mut Fs,
    dev: &Arc<dyn BlockDevice>,
    ino: u32,
    contents: &[u8],
    record: bool,
    now: u64,
) {
    assert!(contents.len() <= BLOCK);
    let mut page = vec![0u8; BLOCK];
    page[..contents.len()].copy_from_slice(contents);
    let runs = fs.place(ino, 0, 1, None).unwrap();
    fs.before_write(ino, [(runs[0].physical, &page[..])].into_iter())
        .unwrap();
    dev.write(runs[0].physical * BLOCK_SECTORS, &page).unwrap();
    if record {
        let new: Vec<Run> = runs.iter().copied().filter(|run| run.new).collect();
        fs.written(ino, &new, contents.len() as u64, now, Some(&page))
            .unwrap();
    } else {
        fs.unplace(&runs.iter().copied().filter(|r| r.new).collect::<Vec<_>>());
    }
}

/// An append made durable the way the kernel does it for one page: the
/// file is told to grow first, and the page reaches the device while the
/// journal is being written, before the flush.
fn append_together(fs: &mut Fs, dev: &Arc<dyn BlockDevice>, ino: u32, contents: &[u8], now: u64) {
    let mut page = vec![0u8; BLOCK];
    page[..contents.len()].copy_from_slice(contents);
    let runs = fs.place(ino, 0, 1, None).unwrap();
    assert!(!runs[0].new);
    fs.before_write(ino, [(runs[0].physical, &page[..])].into_iter())
        .unwrap();
    fs.written(ino, &[], contents.len() as u64, now, Some(&page))
        .unwrap();
    let mut wrote = 0;
    fs.sync_with(&mut || {
        wrote += 1;
        dev.write(runs[0].physical * BLOCK_SECTORS, &page)
    })
    .unwrap();
    assert_eq!(wrote, 1, "the data is waited for once");
}

fn flushes(ops: &[crate::block::crash::Op]) -> usize {
    ops.iter()
        .filter(|op| matches!(op, crate::block::crash::Op::Flush))
        .count()
}

/// Appending to a file inside a block it has, and making that durable,
/// is one write of data, one sector of journal and one flush: the
/// transaction carries the bytes. A crash at any instant leaves the file
/// as it was or grown with the bytes written. And the copy the journal
/// keeps never comes back over bytes written later: neither when the
/// overwrite was made durable without a transaction of its own, nor
/// when it came before the transaction that carried them was written.
#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn an_append_made_durable_is_one_flush_and_its_copy_never_comes_back() {
    for (early, together) in [(false, false), (true, false), (false, true)] {
        let formatted = MemDisk::new(256 * BLOCK_SECTORS);
        Fs::format(&formatted, &FormatOptions::default()).unwrap();
        let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
        let dev: Arc<dyn BlockDevice> = recorder.clone();
        let mut fs = Fs::mount(dev.clone()).unwrap();
        let file = fs
            .create(ROOT_INODE, b"log", S_IFREG | 0o600, 0, 0, 0, 1)
            .unwrap();
        let first: Vec<u8> = (0..100u8).collect();
        page_out(&mut fs, &dev, file, &first, true, 2);
        fs.sync().unwrap();
        recorder.mark(1);

        // The append.
        let mut second = first.clone();
        second.extend((0..128u8).map(|i| 0x80 | i));
        let before = recorder.ops().len();
        // Bytes of the append written over: after it was made durable,
        // or (`early`) while its transaction is still to be written.
        let mut third = second.clone();
        third[150..170].fill(0x33);
        if together {
            // The journal first and the data after, as it may happen
            // when they travel together.
            append_together(&mut fs, &dev, file, &second, 3);
        } else {
            page_out(&mut fs, &dev, file, &second, true, 3);
            if early {
                page_out(&mut fs, &dev, file, &third, false, 4);
            }
            fs.sync().unwrap();
        }
        let ops = recorder.ops();
        if !early {
            assert_eq!(flushes(&ops[before..]), 1, "{:?}", &ops[before..]);
            assert_eq!(
                matches!(ops[before], crate::block::crash::Op::Write { ref data, .. } if data.len() == 512),
                together,
                "the journal goes first only when they travel together"
            );
            let journal: Vec<usize> = journal_writes(&fs, &ops[before..])
                .iter()
                .map(|(_, len)| *len)
                .collect();
            assert_eq!(journal, [512], "one sector of journal");
        }
        recorder.mark(2);
        if !early {
            // As `fdatasync` does it: the data and a flush.
            page_out(&mut fs, &dev, file, &third, false, 4);
            dev.flush().unwrap();
        }
        recorder.mark(3);
        // More appends: each carried by its own transaction.
        let mut fourth = third.clone();
        fourth.extend([0x44; 60]);
        page_out(&mut fs, &dev, file, &fourth, true, 5);
        fs.sync().unwrap();
        recorder.mark(4);
        let mut fifth = fourth.clone();
        fifth.extend([0x55; 300]);
        if together {
            append_together(&mut fs, &dev, file, &fifth, 6);
        } else {
            page_out(&mut fs, &dev, file, &fifth, true, 6);
            fs.sync().unwrap();
        }
        recorder.mark(5);

        // With the journal empty nothing can come back, and writing over
        // the last append costs the write alone.
        fs.checkpoint().unwrap();
        let mut sixth = fifth.clone();
        // Inside one sector, which is whole or not there after a crash.
        sixth[520..540].fill(0x66);
        let before = recorder.ops().len();
        page_out(&mut fs, &dev, file, &sixth, false, 7);
        assert_eq!(recorder.ops().len(), before + 1);
        dev.flush().unwrap();
        recorder.mark(6);
        // Nor does it come back from under a transaction of the other
        // kind, written whole.
        let mut seventh = sixth.clone();
        seventh.extend([0x77; 100]);
        page_out(&mut fs, &dev, file, &seventh, true, 8);
        fs.sync().unwrap();
        recorder.mark(7);
        for i in 0..40 {
            fs.create(
                ROOT_INODE,
                format!("f{i}").as_bytes(),
                S_IFREG | 0o644,
                0,
                0,
                0,
                9,
            )
            .unwrap();
        }
        let before = recorder.ops().len();
        fs.sync().unwrap();
        assert!(
            journal_writes(&fs, &recorder.ops()[before..])
                .iter()
                .all(|(_, len)| *len >= BLOCK),
            "a transaction written whole"
        );
        recorder.mark(8);
        let mut ninth = seventh.clone();
        ninth[600..650].fill(0x99);
        page_out(&mut fs, &dev, file, &ninth, false, 10);
        dev.flush().unwrap();
        recorder.mark(9);

        let ops = recorder.ops();
        explore(
            recorder.base(),
            &ops,
            &Policy {
                torn: 8,
                ..Policy::default()
            },
            |crash, disk| {
                let mut fs = Fs::mount(Arc::new(disk)).map_err(|e| format!("mount: {e:?}"))?;
                fs.check().map_err(|e| format!("check: {e:?}"))?;
                let Some((ino, _)) = fs
                    .lookup(ROOT_INODE, b"log")
                    .map_err(|e| format!("{e:?}"))?
                else {
                    return if crash.marks.is_empty() {
                        Ok(())
                    } else {
                        Err(String::from("the file is gone"))
                    };
                };
                let mut data = vec![0u8; BLOCK];
                let n = fs.read(ino, 0, &mut data).map_err(|e| format!("{e:?}"))?;
                let found = &data[..n];
                // The states the file went through, and the ones a crash
                // may leave given what had been promised.
                let states: [&[u8]; 10] = [
                    &[], &first, &second, &third, &fourth, &fifth, &sixth, &seventh, &seventh,
                    &ninth,
                ];
                let promised = crash.marks.last().copied().unwrap_or(0) as usize;
                // With `early` the file never held the second state on
                // its own once the third was written.
                let from = match promised {
                    2 if early => 3,
                    p => p,
                };
                let upto = (promised + 1).min(9);
                if (from..=upto).any(|i| states[i] == found)
                    || (early && promised == 1 && found == &third[..])
                {
                    Ok(())
                } else {
                    Err(format!(
                        "after mark {promised} the file holds {n} bytes that are none of its states {from} to {upto}"
                    ))
                }
            },
        )
        .unwrap_or_else(|failure| {
            panic!("early {early}, together {together}: {}", report(&failure, &ops))
        });
    }
}

/// An append too long for the transaction to carry is on the device,
/// and flushed, before the transaction that grows the file is written,
/// also when the caller sends the two together.
#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn an_append_too_long_to_carry_is_flushed_before_its_transaction() {
    let formatted = MemDisk::new(256 * BLOCK_SECTORS);
    Fs::format(&formatted, &FormatOptions::default()).unwrap();
    let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = Fs::mount(dev.clone()).unwrap();
    let file = fs
        .create(ROOT_INODE, b"log", S_IFREG | 0o600, 0, 0, 0, 1)
        .unwrap();
    let first: Vec<u8> = (0..100u8).collect();
    page_out(&mut fs, &dev, file, &first, true, 2);
    fs.sync().unwrap();
    recorder.mark(1);
    let mut second = first.clone();
    second.extend([0xaa; 500]);
    let before = recorder.ops().len();
    append_together(&mut fs, &dev, file, &second, 3);
    recorder.mark(2);
    let ops = recorder.ops();
    use crate::block::crash::Op;
    assert!(
        matches!(&ops[before..before + 2], [Op::Write { data, .. }, Op::Flush] if data.len() == BLOCK),
        "{:?}",
        &ops[before..]
    );
    assert_eq!(flushes(&ops[before..]), 2);
    explore(
        recorder.base(),
        &ops,
        &Policy {
            torn: 8,
            ..Policy::default()
        },
        |crash, disk| {
            let mut fs = Fs::mount(Arc::new(disk)).map_err(|e| format!("mount: {e:?}"))?;
            fs.check().map_err(|e| format!("check: {e:?}"))?;
            let Some((ino, _)) = fs
                .lookup(ROOT_INODE, b"log")
                .map_err(|e| format!("{e:?}"))?
            else {
                return if crash.marks.is_empty() {
                    Ok(())
                } else {
                    Err(String::from("the file is gone"))
                };
            };
            let mut data = vec![0u8; BLOCK];
            let n = fs.read(ino, 0, &mut data).map_err(|e| format!("{e:?}"))?;
            let found = &data[..n];
            let allowed: &[&[u8]] = match crash.marks.last() {
                None => &[&[], &first],
                Some(1) => &[&first, &second],
                _ => &[&second],
            };
            if allowed.contains(&found) {
                Ok(())
            } else {
                Err(format!("{n} bytes that the file never held"))
            }
        },
    )
    .unwrap_or_else(|failure| panic!("{}", report(&failure, &ops)));
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn the_journal_wraps_many_times_and_every_crash_recovers() {
    // The smallest journal, and enough commits to go round it several
    // times, with checkpoints forced by lack of room.
    let formatted = MemDisk::new(256 * BLOCK_SECTORS);
    Fs::format(&formatted, &FormatOptions::default()).unwrap();
    let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = Fs::mount(dev).unwrap();
    let mut snapshots = vec![Dump::new()];
    let mut model = Dump::new();
    for i in 0..60u32 {
        let name = format!("f{}", i % 7).into_bytes();
        match fs.lookup(ROOT_INODE, &name).unwrap() {
            Some((ino, _)) if i % 3 == 0 => {
                fs.unlink(ROOT_INODE, &name, false, 1).unwrap();
                fs.release(ino).unwrap();
                model.remove(&name);
            }
            Some((ino, _)) => {
                let size = fs.getattr(ino).unwrap().size;
                fs.write(ino, size, &[i as u8; 3000], 1).unwrap();
                let Some(Item::File { data, .. }) = model.get_mut(&name) else {
                    unreachable!()
                };
                data.extend_from_slice(&[i as u8; 3000]);
            }
            None => {
                let ino = fs
                    .create(ROOT_INODE, &name, S_IFREG | 0o644, 0, 0, 0, 1)
                    .unwrap();
                fs.write(ino, 0, &[i as u8; 100], 1).unwrap();
                model.insert(
                    name,
                    Item::File {
                        data: vec![i as u8; 100],
                        links: 1,
                    },
                );
            }
        }
        snapshots.push(model.clone());
        fs.sync().unwrap();
        recorder.mark(u64::from(i) + 1);
    }
    let (used, ring) = fs.journal_usage();
    assert!(used < ring);
    let ops = recorder.ops();
    let flushes = ops
        .iter()
        .filter(|op| matches!(op, crate::block::crash::Op::Flush))
        .count();
    assert!(
        flushes > 60 + 4,
        "checkpoints happened on their own: {flushes} flushes"
    );
    let policy = Policy {
        exhaustive: 2,
        samples: 3,
        torn: 1,
        seed: 3,
    };
    explore(recorder.base(), &ops, &policy, |crash, disk| {
        let (promised, newest) = promise(&ops, crash.marks);
        recovers_to_a_commit(disk, promised, newest, &snapshots)
    })
    .unwrap_or_else(|failure| panic!("{}", report(&failure, &ops)));
}

#[test]
fn a_full_disk_refuses_writes_and_recovers_the_space() {
    let dev = mem(256);
    let mut fs = new_fs(&dev);
    let free = fs.stats().free_blocks;
    let file = fs
        .create(ROOT_INODE, b"big", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    let chunk = vec![5u8; 16 * BLOCK];
    let mut size = 0u64;
    let error = loop {
        match fs.write(file, size, &chunk, 2) {
            Ok(()) => size += chunk.len() as u64,
            Err(e) => break e,
        }
    };
    assert_eq!(error, FsError::NoSpace);
    // What fitted of the last write is in the file.
    let attr = fs.getattr(file).unwrap();
    assert!(attr.size >= size && attr.size < size + chunk.len() as u64);
    assert!(
        attr.size > (free - 40) * BLOCK as u64,
        "nearly all the disk was usable: {} of {free} blocks",
        attr.size / BLOCK as u64
    );
    // Names still fit for a while (a full disk can be cleaned up), and
    // then they do not; nothing is left half made.
    let mut made = 0;
    let refused = loop {
        match fs.create(
            ROOT_INODE,
            format!("d{made}").as_bytes(),
            S_IFDIR | 0o755,
            0,
            0,
            0,
            3,
        ) {
            Ok(_) => made += 1,
            Err(e) => break e,
        }
    };
    assert_eq!(refused, FsError::NoSpace);
    assert!(made > 0 && made < 10_000, "{made} directories fitted");
    assert_eq!(
        fs.readdir(ROOT_INODE, 0, usize::MAX).unwrap().len(),
        made + 1
    );
    fs.sync().unwrap();
    fs.check().unwrap();
    // Removing the file makes room, but only once the removal is durable:
    // until then a crash would bring the file back, blocks and all.
    fs.unlink(ROOT_INODE, b"big", false, 4).unwrap();
    fs.release(file).unwrap();
    assert_eq!(
        fs.create(ROOT_INODE, b"other", S_IFREG | 0o644, 0, 0, 0, 5),
        Err(FsError::NoSpace)
    );
    fs.sync().unwrap();
    let other = fs
        .create(ROOT_INODE, b"other", S_IFREG | 0o644, 0, 0, 0, 5)
        .unwrap();
    fs.write(other, 0, &chunk, 6).unwrap();
    fs.unmount().unwrap();
    let mut fs = Fs::mount(dev).unwrap();
    assert_eq!(fs.check().unwrap().data_blocks, 16);
}

#[test]
fn a_disk_that_fails_stops_the_file_system_at_the_last_commit() {
    for fail_flush in [false, true] {
        let formatted = MemDisk::new(256 * BLOCK_SECTORS);
        Fs::format(&formatted, &FormatOptions::default()).unwrap();
        let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
        let dev: Arc<dyn BlockDevice> = recorder.clone();
        let mut fs = Fs::mount(dev).unwrap();
        let kept = fs
            .create(ROOT_INODE, b"kept", S_IFREG | 0o644, 0, 0, 0, 1)
            .unwrap();
        fs.write(kept, 0, b"safe", 1).unwrap();
        fs.sync().unwrap();

        let lost = fs
            .create(ROOT_INODE, b"lost", S_IFREG | 0o644, 0, 0, 0, 2)
            .unwrap();
        fs.write(lost, 0, b"gone", 2).unwrap();
        // The data is already written. The commit flushes it and then
        // writes the journal: one or the other fails.
        let at = recorder.position();
        recorder.inject(if fail_flush {
            Fault::Flush { at }
        } else {
            Fault::Write { at: at + 1 }
        });
        assert_eq!(fs.sync(), Err(FsError::Io(IoError::Device)));
        // Nothing more is accepted, and nothing claims to be durable.
        assert!(fs.is_read_only());
        assert_eq!(
            fs.create(ROOT_INODE, b"x", S_IFREG, 0, 0, 0, 3),
            Err(FsError::ReadOnly)
        );
        assert_eq!(fs.sync(), Err(FsError::ReadOnly));
        assert_eq!(fs.write(kept, 0, b"nope", 3), Err(FsError::ReadOnly));
        // Reading still works.
        let mut back = [0u8; 4];
        fs.read(kept, 0, &mut back).unwrap();
        assert_eq!(&back, b"safe");
        drop(fs);

        // Whatever of the failed commit reached the disk, a mount finds
        // the last commit.
        let ops = recorder.ops();
        explore(
            recorder.base(),
            &ops[..],
            &Policy::default(),
            |crash, disk| {
                if crash.scenario.point < ops.len() {
                    return Ok(());
                }
                let mut fs = Fs::mount(Arc::new(disk)).map_err(|e| format!("mount: {e:?}"))?;
                fs.check().map_err(|e| format!("check: {e:?}"))?;
                let names: Vec<_> = fs
                    .readdir(ROOT_INODE, 0, 10)
                    .unwrap()
                    .into_iter()
                    .map(|e| e.name)
                    .collect();
                if names != [b"kept".to_vec()] {
                    Err(format!("found {names:?}"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_or_else(|failure| panic!("{}", report(&failure, &ops)));
    }
}

#[test]
fn a_read_only_device_mounts_with_its_journal_unplayed() {
    let formatted = MemDisk::new(256 * BLOCK_SECTORS);
    Fs::format(&formatted, &FormatOptions::default()).unwrap();
    let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = Fs::mount(dev).unwrap();
    let file = fs
        .create(ROOT_INODE, b"note", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    fs.write(file, 0, b"committed, never checkpointed", 1)
        .unwrap();
    fs.sync().unwrap();
    drop(fs);

    // The disk as a crash right now leaves it, made read-only.
    let image = recorder.current().bytes();
    let frozen = Arc::new(MemDisk::from_bytes(image.clone()).into_read_only());
    let mut fs = Fs::mount(frozen.clone()).unwrap();
    assert!(fs.is_read_only());
    let (ino, _) = fs
        .lookup(ROOT_INODE, b"note")
        .unwrap()
        .expect("the journal was read");
    let mut back = vec![0u8; 100];
    let n = fs.read(ino, 0, &mut back).unwrap();
    assert_eq!(&back[..n], b"committed, never checkpointed");
    assert_eq!(
        fs.create(ROOT_INODE, b"x", S_IFREG, 0, 0, 0, 2),
        Err(FsError::ReadOnly)
    );
    assert_eq!(fs.sync(), Ok(()));
    fs.check().unwrap();
    fs.unmount().unwrap();
    assert_eq!(frozen.bytes(), image, "not a byte was written");
}

/// The journal's last transaction carries bytes of a file that never
/// reached their place, and the device cannot be written: the file reads
/// with those bytes all the same, from whoever reads it through the file
/// system and from whoever reads the device and asks which blocks the
/// journal changes.
#[test]
fn a_read_only_device_reads_the_data_its_journal_carries() {
    let formatted = MemDisk::new(256 * BLOCK_SECTORS);
    Fs::format(&formatted, &FormatOptions::default()).unwrap();
    let recorder = Arc::new(Recorder::from_bytes(formatted.bytes()));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = Fs::mount(dev.clone()).unwrap();
    let file = fs
        .create(ROOT_INODE, b"log", S_IFREG | 0o600, 0, 0, 0, 1)
        .unwrap();
    let first: Vec<u8> = (0..100u8).collect();
    page_out(&mut fs, &dev, file, &first, true, 2);
    fs.sync().unwrap();
    let mut second = first.clone();
    second.extend([0xbb; 90]);
    // The journal is written and the machine stops before the page is.
    let mut page = vec![0u8; BLOCK];
    page[..second.len()].copy_from_slice(&second);
    let physical = fs.place(file, 0, 1, None).unwrap()[0].physical;
    fs.written(file, &[], second.len() as u64, 3, Some(&page))
        .unwrap();
    let mut image = None;
    fs.sync_with(&mut || {
        image = Some(recorder.current().bytes());
        Ok(())
    })
    .unwrap();
    let frozen = Arc::new(MemDisk::from_bytes(image.unwrap()).into_read_only());
    let mut fs = Fs::mount(frozen.clone()).unwrap();
    assert!(fs.is_read_only() && fs.has_patched());
    let mut back = vec![0u8; BLOCK];
    let n = fs.read(file, 0, &mut back).unwrap();
    assert_eq!(&back[..n], &second[..]);
    assert_eq!(&fs.patched(physical).unwrap()[..second.len()], &second[..]);
    assert!(fs.patched(physical + 1).is_none());
    // The same disk, writable: mounting puts the bytes in their place.
    let thawed: Arc<dyn BlockDevice> = Arc::new(MemDisk::from_bytes(frozen.bytes()));
    let mut fs = Fs::mount(thawed.clone()).unwrap();
    assert!(!fs.has_patched());
    let mut raw = vec![0u8; BLOCK];
    thawed.read(physical * BLOCK_SECTORS, &mut raw).unwrap();
    assert_eq!(&raw[..second.len()], &second[..]);
    let n = fs.read(file, 0, &mut back).unwrap();
    assert_eq!(&back[..n], &second[..]);
}

#[test]
fn a_journal_left_by_an_earlier_file_system_is_not_replayed() {
    // Format, commit one transaction, and format again with another
    // identity. The old transaction is still in the journal, exactly
    // where the new file system expects its first one.
    let disk = Arc::new(MemDisk::new(256 * BLOCK_SECTORS));
    let dev: Arc<dyn BlockDevice> = disk.clone();
    Fs::format(
        &*dev,
        &FormatOptions {
            uuid: [1; 16],
            ..FormatOptions::default()
        },
    )
    .unwrap();
    let mut fs = Fs::mount(dev.clone()).unwrap();
    fs.create(ROOT_INODE, b"ghost", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    fs.sync().unwrap();
    drop(fs);
    let old_journal = disk.bytes();

    Fs::format(
        &*dev,
        &FormatOptions {
            uuid: [2; 16],
            ..FormatOptions::default()
        },
    )
    .unwrap();
    // Put the old transaction back where `format` cleared its first block.
    let sb = Fs::mount(dev.clone()).unwrap().superblock().clone();
    let at = ((sb.journal_start + 1) * BLOCK as u64) as usize;
    dev.write(
        (sb.journal_start + 1) * BLOCK_SECTORS,
        &old_journal[at..at + BLOCK],
    )
    .unwrap();

    let mut fs = Fs::mount(dev).unwrap();
    assert_eq!(fs.lookup(ROOT_INODE, b"ghost").unwrap(), None);
    fs.check().unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn damage_anywhere_in_the_metadata_is_an_error_never_a_panic() {
    // Build a file system with a bit of everything, then mount copies of
    // it with bytes changed. Whatever the damage, every operation returns
    // (with an error or not): nothing indexes out of bounds, loops for
    // ever or overflows.
    let dev = mem(384);
    let mut work = Workload::new(new_fs(&dev), 77);
    for _ in 0..250 {
        work.step();
    }
    work.fs.sync().unwrap();
    let Workload { fs, .. } = work;
    // Leave a transaction in the journal for half the copies.
    let mut fs = fs;
    let extra = fs
        .create(ROOT_INODE, b"in the journal", S_IFDIR | 0o755, 0, 0, 0, 1)
        .unwrap();
    fs.create(extra, b"child", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    fs.sync().unwrap();
    let sb = fs.superblock().clone();
    drop(fs);
    let mut image = vec![0u8; 384 * BLOCK];
    dev.read(0, &mut image).unwrap();

    let mut rng = Rng(2024);
    let mut mounted = 0;
    for round in 0..soak(12) * 250 {
        let mut bad = image.clone();
        // Damage goes where metadata is: the fixed regions and the blocks
        // right after them, where the inodes and directories of a young
        // file system are.
        for _ in 0..1 + rng.below(4) {
            let block = match rng.below(4) {
                0 => rng.below(3) as u64,
                1 => sb.journal_start + rng.below(12) as u64,
                2 => BITMAP_START + rng.below(sb.bitmap_blocks as usize) as u64,
                _ => sb.data_start() + rng.below(40) as u64,
            };
            let at = block as usize * BLOCK + rng.below(BLOCK);
            match rng.below(3) {
                0 => bad[at] ^= 1 << rng.below(8),
                1 => bad[at] = rng.next() as u8,
                _ => {
                    let len = rng.below(64).min(bad.len() - at);
                    let fill = [0u8, 0xff][rng.below(2)];
                    bad[at..at + len].fill(fill);
                }
            }
        }
        // Checksums stop most damage at the door. To reach the code
        // behind them, half the rounds give every block a valid checksum
        // again, as damage made by a bug rather than by the disk has.
        if round % 2 == 0 {
            for block in ROOT_BLOCK..384 {
                let data = &mut bad[block as usize * BLOCK..(block as usize + 1) * BLOCK];
                if [ROOT_MAGIC, NODE_MAGIC, DIR_MAGIC, DESC_MAGIC, COMMIT_MAGIC]
                    .contains(&get_u32(data, 0))
                {
                    if block == ROOT_BLOCK {
                        reseal_inode(INODE_FILE, &mut data[INODE_SIZE..2 * INODE_SIZE]);
                    }
                    seal(data);
                } else if block == sb.data_start() {
                    // The first block of the inode file.
                    for ino in 0..INODES_PER_BLOCK {
                        let at = ino as usize * INODE_SIZE;
                        reseal_inode(ino, &mut data[at..at + INODE_SIZE]);
                    }
                }
            }
        }
        let disk: Arc<dyn BlockDevice> = Arc::new(MemDisk::from_bytes(bad));
        let Ok(mut fs) = Fs::mount(disk) else {
            continue;
        };
        mounted += 1;
        let _ = fs.check();
        let _ = dump_lossy(&mut fs);
        let _ = fs
            .create(ROOT_INODE, b"new", S_IFREG | 0o644, 0, 0, 0, 1)
            .and_then(|ino| fs.write(ino, 0, &[1; 9000], 1));
        let _ = fs.unlink(ROOT_INODE, b"in the journal", true, 1);
        let _ = fs.sync();
    }
    assert!(
        mounted > 100,
        "some damaged copies mount, so the code behind the mount is reached: {mounted}"
    );
}

/// Found by the fuzzer (`fuzz/seeds/burrow/parent-with-no-links`): a
/// directory whose link count the disk says is zero lost one more when a
/// directory inside it was removed, and the subtraction overflowed.
#[test]
fn a_link_count_that_is_too_low_on_disk_is_not_a_panic() {
    let dev = mem(128);
    let mut fs = new_fs(&dev);
    let dir = fs
        .create(ROOT_INODE, b"d", S_IFDIR | 0o755, 0, 0, 0, 1)
        .unwrap();
    fs.create(dir, b"sub", S_IFDIR | 0o755, 0, 0, 0, 1).unwrap();
    fs.sync().unwrap();
    fs.checkpoint().unwrap();
    let first = fs.superblock().data_start() as usize;
    drop(fs);
    let mut image = vec![0u8; 128 * BLOCK];
    dev.read(0, &mut image).unwrap();
    // The first block of the inode file holds the first inodes.
    assert!(dir < INODES_PER_BLOCK);
    let at = first * BLOCK + dir as usize * INODE_SIZE;
    put_u32(&mut image, at + 4, 0);
    reseal_inode(dir, &mut image[at..at + INODE_SIZE]);

    let mut fs = Fs::mount(Arc::new(MemDisk::from_bytes(image))).unwrap();
    assert_eq!(fs.getattr(dir).unwrap().nlink, 0);
    let gone = fs.unlink(dir, b"sub", true, 2).unwrap();
    fs.release(gone.ino).unwrap();
    assert_eq!(fs.getattr(dir).unwrap().nlink, 0);
    assert_eq!(fs.lookup(dir, b"sub").unwrap(), None);
}

/// Found by the fuzzer (`fuzz/seeds/burrow/no-inodes-in-use`): the root
/// block said that no inode was in use, and freeing one took the count
/// below zero.
#[test]
fn a_count_of_inodes_that_is_too_low_on_disk_is_not_a_panic() {
    let dev = mem(128);
    let mut fs = new_fs(&dev);
    let ino = fs
        .create(ROOT_INODE, b"f", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    fs.sync().unwrap();
    fs.checkpoint().unwrap();
    drop(fs);
    let mut image = vec![0u8; 128 * BLOCK];
    dev.read(0, &mut image).unwrap();
    let root = &mut image[ROOT_BLOCK as usize * BLOCK..][..BLOCK];
    assert_eq!(get_u32(root, 12), 2, "the root directory and the file");
    put_u32(root, 12, 0);
    seal(root);

    let mut fs = Fs::mount(Arc::new(MemDisk::from_bytes(image))).unwrap();
    // More in use than there are, as the disk tells it.
    let _ = fs.stats();
    let gone = fs.unlink(ROOT_INODE, b"f", false, 2).unwrap();
    assert_eq!(gone.ino, ino);
    fs.release(ino).unwrap();
    assert_eq!(fs.lookup(ROOT_INODE, b"f").unwrap(), None);
    fs.sync().unwrap();
}

fn reseal_inode(ino: u32, raw: &mut [u8]) {
    let crc = crc32c(crc32c(0, &ino.to_le_bytes()), &raw[..252]);
    put_u32(raw, 252, crc);
}

/// Walks a file system that may be damaged: errors skip what they hit.
fn dump_lossy(fs: &mut Fs) -> usize {
    let mut seen = 0;
    let mut queue = vec![ROOT_INODE];
    let mut budget = 5000;
    while let Some(dir) = queue.pop() {
        let mut cookie = 0;
        while let Ok(entries) = fs.readdir(dir, cookie, 16) {
            let Some(last) = entries.last() else { break };
            cookie = last.next;
            for entry in entries {
                budget -= 1;
                if budget == 0 {
                    return seen;
                }
                seen += 1;
                let Ok(inode) = fs.getattr(entry.ino) else {
                    continue;
                };
                if inode.is_dir() {
                    queue.push(entry.ino);
                } else {
                    let mut data = vec![0u8; 20_000];
                    let _ = fs.read(entry.ino, 0, &mut data);
                    let _ = fs.readlink(entry.ino);
                }
            }
        }
    }
    seen
}

#[test]
fn rename_moves_directories_and_keeps_the_tree_a_tree() {
    let dev = mem(512);
    let mut fs = new_fs(&dev);
    let a = fs
        .create(ROOT_INODE, b"a", S_IFDIR | 0o755, 0, 0, 0, 1)
        .unwrap();
    let b = fs.create(a, b"b", S_IFDIR | 0o755, 0, 0, 0, 1).unwrap();
    let c = fs.create(b, b"c", S_IFDIR | 0o755, 0, 0, 0, 1).unwrap();
    let file = fs
        .create(ROOT_INODE, b"file", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    assert_eq!(
        fs.rename(ROOT_INODE, b"a", c, b"a", 2),
        Err(FsError::Invalid),
        "into its own grandchild"
    );
    assert_eq!(
        fs.rename(ROOT_INODE, b"a", a, b"self", 2),
        Err(FsError::Invalid)
    );
    assert_eq!(
        fs.rename(ROOT_INODE, b"missing", a, b"x", 2),
        Err(FsError::NotFound)
    );
    assert_eq!(
        fs.rename(ROOT_INODE, b"file", ROOT_INODE, b"a", 2),
        Err(FsError::IsDir)
    );
    assert_eq!(
        fs.rename(ROOT_INODE, b"a", ROOT_INODE, b"file", 2),
        Err(FsError::NotDir)
    );
    assert_eq!(
        fs.rename(a, b"b", ROOT_INODE, b"a", 2),
        Err(FsError::NotEmpty)
    );
    // c moves up to the root: the link counts follow.
    assert_eq!(fs.rename(b, b"c", ROOT_INODE, b"c", 3), Ok(None));
    assert_eq!(fs.parent(c).unwrap(), ROOT_INODE);
    assert_eq!(
        (
            fs.getattr(b).unwrap().nlink,
            fs.getattr(ROOT_INODE).unwrap().nlink
        ),
        (2, 4)
    );
    // A file replaces a file; the old one goes when released.
    let other = fs.create(c, b"other", S_IFREG | 0o644, 0, 0, 0, 3).unwrap();
    assert_eq!(
        fs.rename(ROOT_INODE, b"file", c, b"other", 4),
        Ok(Some(Unlinked {
            ino: other,
            last: true
        }))
    );
    fs.release(other).unwrap();
    assert_eq!(fs.lookup(c, b"other").unwrap(), Some((file, 8)));
    // A directory replaces an empty directory, whatever it holds itself;
    // it cannot replace one that holds something.
    let d = fs
        .create(ROOT_INODE, b"d", S_IFDIR | 0o755, 0, 0, 0, 5)
        .unwrap();
    assert_eq!(
        fs.rename(ROOT_INODE, b"d", ROOT_INODE, b"c", 5),
        Err(FsError::NotEmpty),
        "c holds a file"
    );
    assert_eq!(
        fs.rename(ROOT_INODE, b"c", a, b"b", 6),
        Ok(Some(Unlinked { ino: b, last: true }))
    );
    fs.release(b).unwrap();
    assert_eq!(fs.parent(c).unwrap(), a);
    assert_eq!(fs.lookup(a, b"b").unwrap(), Some((c, 4)));
    assert_eq!(
        (
            fs.getattr(a).unwrap().nlink,
            fs.getattr(ROOT_INODE).unwrap().nlink
        ),
        (3, 4)
    );
    assert_eq!(fs.parent(d).unwrap(), ROOT_INODE);
    fs.sync().unwrap();
    fs.check().unwrap();
}

#[test]
fn growing_a_file_never_uncovers_what_a_truncation_cut() {
    let dev = mem(512);
    let mut fs = new_fs(&dev);
    let file = fs
        .create(ROOT_INODE, b"f", S_IFREG | 0o644, 0, 0, 0, 1)
        .unwrap();
    fs.write(file, 0, &[0xee; 2 * BLOCK], 1).unwrap();
    fs.truncate(file, 100, 2).unwrap();
    fs.sync().unwrap();
    // Grow by truncation, and by a write far past the end.
    fs.truncate(file, 3000, 3).unwrap();
    let mut back = vec![0u8; 3000];
    fs.read(file, 0, &mut back).unwrap();
    assert!(back[..100].iter().all(|b| *b == 0xee) && back[100..].iter().all(|b| *b == 0));
    fs.truncate(file, 50, 4).unwrap();
    fs.write(file, 10 * BLOCK as u64, b"far", 5).unwrap();
    let mut back = vec![0u8; BLOCK];
    fs.read(file, 0, &mut back).unwrap();
    assert!(back[..50].iter().all(|b| *b == 0xee) && back[50..].iter().all(|b| *b == 0));
    fs.sync().unwrap();
    fs.check().unwrap();
}

#[test]
fn attributes_change_and_persist() {
    let dev = mem(512);
    let mut fs = new_fs(&dev);
    let file = fs
        .create(ROOT_INODE, b"f", S_IFREG | 0o644, 1, 2, 0, 10)
        .unwrap();
    let fifo = fs
        .create(ROOT_INODE, b"pipe", S_IFIFO | 0o600, 0, 0, 0, 10)
        .unwrap();
    let node = fs
        .create(ROOT_INODE, b"null", S_IFCHR | 0o666, 0, 0, 0x0103, 10)
        .unwrap();
    fs.setattr(
        file,
        &SetAttr {
            mode: Some(0o4755),
            uid: Some(7),
            mtime: Some(99),
            ..SetAttr::default()
        },
        20,
    )
    .unwrap();
    assert_eq!(fs.truncate(fifo, 0, 1), Err(FsError::Invalid));
    assert_eq!(fs.truncate(ROOT_INODE, 0, 1), Err(FsError::IsDir));
    assert_eq!(
        fs.link(ROOT_INODE, ROOT_INODE, b"loop", 1),
        Err(FsError::Invalid),
        "no second name for a directory"
    );
    fs.unmount().unwrap();
    let mut fs = Fs::mount(dev).unwrap();
    let attr = fs.getattr(file).unwrap();
    assert_eq!(
        (
            attr.mode, attr.uid, attr.gid, attr.mtime, attr.ctime, attr.btime
        ),
        (S_IFREG | 0o4755, 7, 2, 99, 20, 10)
    );
    assert_eq!(fs.getattr(node).unwrap().rdev, 0x0103);
    assert_eq!(fs.lookup(ROOT_INODE, b"pipe").unwrap(), Some((fifo, 1)));
    fs.check().unwrap();
}

/// Not a test of behaviour: prints what the operations on names cost, so
/// that a change to the engine can be judged. Run it on its own:
/// `cargo test -p jk-core --release names_cost -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn names_cost() {
    use std::time::Instant;
    const FILES: u32 = 2000;
    let dev = mem(64 * 1024);
    let mut fs = new_fs(&dev);
    let dir = fs
        .create(ROOT_INODE, b"many", S_IFDIR | 0o755, 0, 0, 0, 1)
        .unwrap();
    let name = |i: u32| format!("file-{i:05}").into_bytes();
    let page = vec![7u8; BLOCK];
    let per = |what: &str, start: Instant| {
        std::println!(
            "{what}: {:.0} ns",
            start.elapsed().as_nanos() as f64 / f64::from(FILES)
        );
    };
    let start = Instant::now();
    for i in 0..FILES {
        let ino = fs
            .create(dir, &name(i), S_IFREG | 0o644, 0, 0, 0, 2)
            .unwrap();
        fs.write(ino, 0, &page, 3).unwrap();
    }
    per("create and write a block", start);
    let start = Instant::now();
    fs.sync().unwrap();
    per("sync, per file", start);
    // More rounds give a profiler something to look at.
    let rounds: u32 = std::env::var("NAMES_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let start = Instant::now();
    for _ in 0..rounds {
        for i in 0..FILES {
            let (ino, _) = fs.lookup(dir, &name(i)).unwrap().unwrap();
            fs.getattr(ino).unwrap();
        }
    }
    std::println!(
        "look up and get attributes: {:.0} ns",
        start.elapsed().as_nanos() as f64 / f64::from(FILES) / f64::from(rounds)
    );
    let start = Instant::now();
    for i in 0..FILES {
        let gone = fs.unlink(dir, &name(i), false, 4).unwrap();
        fs.release(gone.ino).unwrap();
    }
    per("unlink and release", start);
    let start = Instant::now();
    fs.sync().unwrap();
    per("sync, per file", start);
    // Rounds of the whole cycle, for a profiler.
    let churn: u32 = std::env::var("NAMES_CHURN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    for _ in 0..churn {
        for i in 0..FILES {
            let ino = fs
                .create(dir, &name(i), S_IFREG | 0o644, 0, 0, 0, 2)
                .unwrap();
            fs.write(ino, 0, &page, 3).unwrap();
        }
        for i in 0..FILES {
            let gone = fs.unlink(dir, &name(i), false, 4).unwrap();
            fs.release(gone.ino).unwrap();
        }
        fs.sync().unwrap();
    }
}

/// The blocks of a removed file are given back to the host once the
/// removal is durable, and not before.
#[test]
fn the_blocks_of_a_removed_file_are_discarded_once_the_removal_is_durable() {
    use crate::block::crash::Op;
    let recorder = Arc::new(Recorder::new(4096 * 8));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = new_fs(&dev);
    let ino = fs
        .create(ROOT_INODE, b"big", S_IFREG | 0o644, 0, 0, 0, 2)
        .unwrap();
    fs.write(ino, 0, &vec![5; 200_000], 2).unwrap();
    fs.sync().unwrap();
    let extents = fs.extents(ino).unwrap();
    assert_eq!(extents.len(), 1, "written in order: {extents:?}");
    let (_, start, len) = extents[0];
    let discards = |r: &Recorder| -> Vec<(usize, u64, u64)> {
        r.ops()
            .iter()
            .enumerate()
            .filter_map(|(i, op)| match op {
                Op::Discard { sector, count } => Some((i, *sector, *count)),
                _ => None,
            })
            .collect()
    };
    fs.unlink(ROOT_INODE, b"big", false, 3).unwrap();
    fs.release(ino).unwrap();
    assert_eq!(discards(&recorder), [], "nothing durable says it is free");
    fs.sync().unwrap();
    let found = discards(&recorder);
    assert_eq!(
        found.iter().map(|d| (d.1, d.2)).collect::<Vec<_>>(),
        [(start * 8, u64::from(len) * 8)]
    );
    // After the flush that made the removal durable.
    let ops = recorder.ops();
    assert!(matches!(ops[found[0].0 - 1], Op::Flush));
}

/// The writes of `ops` that land in the journal, as `(sector, bytes)`.
fn journal_writes(fs: &Fs, ops: &[crate::block::crash::Op]) -> Vec<(u64, usize)> {
    let sb = fs.superblock();
    let journal = sb.journal_start * BLOCK_SECTORS..sb.data_start() * BLOCK_SECTORS;
    ops.iter()
        .filter_map(|op| match op {
            crate::block::crash::Op::Write { sector, data } if journal.contains(sector) => {
                Some((*sector, data.len()))
            }
            _ => None,
        })
        .collect()
}

/// A change of a few bytes, such as the size and the time of a file that
/// grew, costs the journal one sector, and eight of them share a block.
#[test]
fn a_small_transaction_is_one_sector_of_the_journal() {
    let recorder = Arc::new(Recorder::new(4096 * 8));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = new_fs(&dev);
    let ino = fs
        .create(ROOT_INODE, b"log", S_IFREG | 0o644, 0, 0, 0, 2)
        .unwrap();
    fs.write(ino, 0, &[1; 100], 2).unwrap();
    fs.sync().unwrap();
    let mut sectors = Vec::new();
    for n in 1..=10u64 {
        let before = recorder.position();
        fs.write(ino, n * 100, &[n as u8; 100], 2 + n).unwrap();
        fs.sync().unwrap();
        let writes = journal_writes(&fs, &recorder.ops()[before..]);
        assert_eq!(writes.len(), 1, "append {n}: {writes:?}");
        assert_eq!(writes[0].1, 512, "append {n}");
        sectors.push(writes[0].0);
    }
    // One after the other, and never the same one twice.
    for pair in sectors.windows(2) {
        assert_eq!(pair[1], pair[0] + 1, "{sectors:?}");
    }
    // The power goes; the journal is all there is of those appends.
    drop(fs);
    let mut fs = Fs::mount(Arc::new(recorder.current())).unwrap();
    fs.check().unwrap();
    let mut data = vec![0; 2000];
    assert_eq!(fs.read(ino, 0, &mut data).unwrap(), 1100);
    for n in 0..=10usize {
        let want = if n == 0 { 1 } else { n as u8 };
        assert!(data[n * 100..(n + 1) * 100].iter().all(|b| *b == want));
    }
}

/// Small transactions and large ones follow each other in the journal in
/// any order, and a mount after a crash finds them all.
#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn small_and_large_transactions_replay_in_order() {
    let recorder = Arc::new(Recorder::new(4096 * 8));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = new_fs(&dev);
    let ino = fs
        .create(ROOT_INODE, b"log", S_IFREG | 0o644, 0, 0, 0, 2)
        .unwrap();
    fs.sync().unwrap();
    let mut len = 0u64;
    let (mut small, mut large) = (0, 0);
    for round in 0..40u64 {
        let before = recorder.position();
        if round % 7 == 3 {
            // A directory takes a block of its own: nothing to compare
            // it with, so the blocks travel whole.
            let name = format!("dir-{round}");
            let dir = fs
                .create(ROOT_INODE, name.as_bytes(), S_IFDIR | 0o755, 0, 0, 0, round)
                .unwrap();
            fs.create(dir, b"inside", S_IFREG | 0o600, 0, 0, 0, round)
                .unwrap();
        } else {
            fs.write(ino, len, &[round as u8; 300], round).unwrap();
            len += 300;
        }
        fs.sync().unwrap();
        match journal_writes(&fs, &recorder.ops()[before..])[..] {
            [(_, 512)] => small += 1,
            _ => large += 1,
        }
    }
    assert!(small >= 20 && large >= 5, "{small} small, {large} large");
    drop(fs);
    let disk = Arc::new(recorder.current());
    let mut fs = Fs::mount(disk.clone()).unwrap();
    fs.check().unwrap();
    assert_eq!(fs.getattr(ino).unwrap().size, len);
    for round in (0..40u64).filter(|r| r % 7 == 3) {
        let name = format!("dir-{round}");
        let (dir, _) = fs.lookup(ROOT_INODE, name.as_bytes()).unwrap().unwrap();
        assert!(fs.lookup(dir, b"inside").unwrap().is_some(), "{name}");
    }
    // And it goes on from there.
    fs.write(ino, len, &[9; 10], 99).unwrap();
    fs.sync().unwrap();
    drop(fs);
    let mut fs = Fs::mount(Arc::new(MemDisk::from_bytes(disk.bytes()))).unwrap();
    fs.check().unwrap();
    assert_eq!(fs.getattr(ino).unwrap().size, len + 10);
}

/// A one-sector transaction that names a place its bytes may not go (the
/// superblock, the journal, past the end of the disk or of a block) is
/// not a transaction, whatever its hash says; nor is one whose hash does
/// not match, because a byte changed or because another file system
/// wrote it.
#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_small_transaction_that_is_damaged_or_foreign_is_ignored() {
    let recorder = Arc::new(Recorder::new(4096 * 8));
    let dev: Arc<dyn BlockDevice> = recorder.clone();
    let mut fs = new_fs(&dev);
    let ino = fs
        .create(ROOT_INODE, b"log", S_IFREG | 0o644, 0, 0, 0, 2)
        .unwrap();
    fs.write(ino, 0, &[1; 100], 2).unwrap();
    fs.sync().unwrap();
    let before = recorder.position();
    fs.write(ino, 100, &[2; 100], 3).unwrap();
    fs.sync().unwrap();
    let (last, _) = journal_writes(&fs, &recorder.ops()[before..])[0];
    let sb = fs.superblock().clone();
    let (key, seq) = (super::journal::journal_key(&sb), fs.next_seq);
    drop(fs);
    let image = recorder.current().bytes();

    let record = |target: u64, at: usize| {
        let old: Arc<[u8]> = Arc::from(vec![0u8; BLOCK]);
        let mut new = vec![0u8; BLOCK];
        new[at..at + 4].fill(0xee);
        let blocks = [(target, Arc::from(new))];
        let base = BTreeMap::from([(target, Some(old))]);
        super::journal::encode_mini(&key, seq, &blocks, &base, &[], 0).unwrap()
    };
    let try_with = |sector: [u8; 512]| {
        let mut bad = image.clone();
        let at = (last as usize + 1) * 512;
        bad[at..at + 512].copy_from_slice(&sector);
        let mut fs = Fs::mount(Arc::new(MemDisk::from_bytes(bad))).unwrap();
        fs.check().unwrap();
        (fs.next_seq, fs.getattr(ino).unwrap().size)
    };
    for target in [
        0,
        1,
        sb.journal_start,
        sb.data_start() - 1,
        sb.blocks,
        u64::MAX,
    ] {
        assert_eq!(try_with(record(target, 8)), (seq, 200), "block {target}");
    }
    // Lengths that leave the block or the record.
    let good = record(sb.data_start() + 40, 4000);
    for (field, value) in [
        (42usize, 4093u16),
        (42, 0xffff),
        (40, 4095),
        (6, 44),
        (6, 600),
        (4, 60),
    ] {
        let mut sector = good;
        put_u16(&mut sector, field, value);
        // The hash is made to match: only the bounds can refuse it.
        put_u64(&mut sector, 24, 0);
        let used = (get_u16(&sector, 6) as usize).min(512);
        let mut hash = SipHash::new(&key);
        hash.write(&sector[..used]);
        put_u64(&mut sector, 24, hash.finish());
        assert_eq!(try_with(sector), (seq, 200), "field {field} = {value}");
    }
    // A byte that changed on the way, anywhere in the record.
    let used = get_u16(&good, 6) as usize;
    for at in [0, 5, 9, 17, 25, 33, 41, 43, used - 1] {
        let mut sector = good;
        sector[at] ^= 0x10;
        assert_eq!(try_with(sector), (seq, 200), "byte {at}");
    }
    // One that an earlier file system on this device left exactly here,
    // with the sequence number this one expects: its key was another.
    let mut other = key;
    other[3] ^= 1;
    let old: Arc<[u8]> = Arc::from(vec![0u8; BLOCK]);
    let mut new = vec![0u8; BLOCK];
    new[4000..4004].fill(0xee);
    let target = sb.data_start() + 40;
    let stale = super::journal::encode_mini(
        &other,
        seq,
        &[(target, Arc::from(new))],
        &BTreeMap::from([(target, Some(old))]),
        &[],
        0,
    )
    .unwrap();
    assert_eq!(try_with(stale), (seq, 200));
    // The same record untouched is a transaction: the test would pass
    // for the wrong reason if nothing were ever accepted there.
    assert_eq!(try_with(good).0, seq + 1);
}

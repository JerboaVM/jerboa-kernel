//! A Burrow image that something damaged.
//!
//! The input is a list of patches to the metadata of a small image with a
//! bit of everything in it: directories, files of one and of many
//! extents, symbolic links, a removed file, transactions of both kinds in the journal.
//! The patched image is mounted and used. Under the fuzzer every checksum
//! is taken as good (`format::sum_matches`), so the patches reach the
//! code that reads the structures and not only the code that rejects
//! them. Nothing may panic, index out of bounds, overflow or run without
//! end: a damaged image is an error, or a file system that works.
#![no_main]

use std::sync::{Arc, OnceLock};

use jk_core::block::BlockDevice;
use jk_core::block::crash::MemDisk;
use jk_core::burrow::format::{S_IFDIR, S_IFREG};
use jk_core::burrow::{BLOCK, FormatOptions, Fs, ROOT_INODE};
use libfuzzer_sys::fuzz_target;

const BLOCKS: usize = 384;

/// The image every run starts from, and where its metadata begins.
fn base() -> &'static (Vec<u8>, usize, usize) {
    static BASE: OnceLock<(Vec<u8>, usize, usize)> = OnceLock::new();
    BASE.get_or_init(|| {
        let dev: Arc<dyn BlockDevice> = Arc::new(MemDisk::new((BLOCKS * BLOCK / 512) as u64));
        Fs::format(
            &*dev,
            &FormatOptions {
                uuid: [7; 16],
                now_ns: 1,
                ..FormatOptions::default()
            },
        )
        .unwrap();
        let mut fs = Fs::mount(dev.clone()).unwrap();
        let dir = fs
            .create(ROOT_INODE, b"dir", S_IFDIR | 0o755, 0, 0, 0, 2)
            .unwrap();
        for i in 0..40u32 {
            let name = format!("file-{i:02}");
            let ino = fs
                .create(dir, name.as_bytes(), S_IFREG | 0o644, 0, 0, 0, 3)
                .unwrap();
            fs.write(ino, 0, &vec![i as u8; 100 * i as usize], 3)
                .unwrap();
        }
        // A file in many pieces: its extents need a tree.
        let sparse = fs
            .create(ROOT_INODE, b"sparse", S_IFREG | 0o644, 0, 0, 0, 4)
            .unwrap();
        for i in 0..30u64 {
            fs.write(sparse, i * 3 * BLOCK as u64, &[9; 10], 4).unwrap();
        }
        fs.symlink(ROOT_INODE, b"link", b"dir/file-07", 0, 0, 5)
            .unwrap();
        fs.symlink(dir, b"long", &[b'a'; 400], 0, 0, 5).unwrap();
        let sub = fs.create(dir, b"sub", S_IFDIR | 0o700, 1, 1, 0, 6).unwrap();
        fs.create(sub, b"leaf", S_IFREG | 0o600, 1, 1, 0, 6)
            .unwrap();
        // Removed and not released: an orphan for the next mount.
        fs.unlink(dir, b"file-03", false, 7).unwrap();
        fs.sync().unwrap();
        fs.checkpoint().unwrap();
        // And a transaction left in the journal.
        fs.create(ROOT_INODE, b"journaled", S_IFDIR | 0o755, 0, 0, 0, 8)
            .unwrap();
        fs.rename(dir, b"file-05", ROOT_INODE, b"moved", 8).unwrap();
        fs.sync().unwrap();
        // And two of the small kind, which are a sector each.
        fs.write(sparse, 5, &[8; 20], 8).unwrap();
        fs.sync().unwrap();
        fs.unlink(dir, b"file-09", false, 8).unwrap();
        fs.sync().unwrap();
        // And one that carries bytes of a file: an append inside the
        // block the file ends in, as the kernel's cache records it.
        let (log, _) = fs.lookup(dir, b"file-07").unwrap().unwrap();
        let at = fs.place(log, 0, 1, None).unwrap()[0].physical;
        let mut page = vec![0u8; BLOCK];
        page[..750].fill(7);
        dev.write(at * (BLOCK / 512) as u64, &page).unwrap();
        fs.written(log, &[], 750, 9, Some(&page)).unwrap();
        fs.sync().unwrap();
        let sb = fs.superblock().clone();
        drop(fs);
        let mut image = vec![0u8; BLOCKS * BLOCK];
        dev.read(0, &mut image).unwrap();
        (image, sb.journal_start as usize, sb.data_start() as usize)
    })
}

/// Reads what it can of a tree that may loop or lie about its sizes.
fn walk(fs: &mut Fs) {
    let mut queue = vec![ROOT_INODE];
    let mut budget = 400;
    let mut data = vec![0u8; 3 * BLOCK];
    while let Some(dir) = queue.pop() {
        let mut cookie = 0;
        while let Ok(entries) = fs.readdir(dir, cookie, 16) {
            let Some(last) = entries.last() else { break };
            cookie = last.next;
            for entry in entries {
                budget -= 1;
                if budget == 0 {
                    return;
                }
                let _ = fs.lookup(dir, &entry.name);
                let Ok(inode) = fs.getattr(entry.ino) else {
                    continue;
                };
                if inode.is_dir() {
                    queue.push(entry.ino);
                    let _ = fs.parent(entry.ino);
                } else {
                    let _ = fs.read(entry.ino, 0, &mut data);
                    let _ = fs.read(entry.ino, inode.size.saturating_sub(100), &mut data);
                    let _ = fs.readlink(entry.ino);
                    let _ = fs.extents(entry.ino);
                }
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let (image, journal, first) = base();
    let mut bad = image.clone();
    // A patch: which block, where in it, how many bytes, the bytes.
    let mut rest = data;
    while let Some((head, tail)) = rest.split_first_chunk::<4>() {
        let block = match head[0] % 4 {
            0 => head[1] as usize % 3,
            1 => journal + head[1] as usize % 16,
            // The bitmap is between the root block and the journal.
            2 => 3 + head[1] as usize % (journal - 3).max(1),
            _ => first + head[1] as usize % 64,
        };
        let at = u16::from_le_bytes([head[2], head[3]]) as usize % BLOCK;
        let Some((&len, tail)) = tail.split_first() else {
            break;
        };
        let len = (len as usize % 33).min(tail.len()).min(BLOCK - at);
        let start = block * BLOCK + at;
        bad[start..start + len].copy_from_slice(&tail[..len]);
        rest = &tail[len..];
    }
    let disk: Arc<dyn BlockDevice> = Arc::new(MemDisk::from_bytes(bad));
    let Ok(mut fs) = Fs::mount(disk) else {
        return;
    };
    let _ = fs.check();
    walk(&mut fs);
    // And changes: what a damaged structure makes of them is an error at
    // worst.
    let made = fs.create(ROOT_INODE, b"new", S_IFREG | 0o644, 0, 0, 0, 9);
    if let Ok(ino) = made {
        let _ = fs.write(ino, 0, &[1; 9000], 9);
        let _ = fs.truncate(ino, 100, 9);
        let _ = fs.release(ino);
    }
    if let Ok(Some((dir, _))) = fs.lookup(ROOT_INODE, b"dir") {
        let _ = fs.create(dir, b"another", S_IFDIR | 0o755, 0, 0, 0, 9);
        let _ = fs.rename(dir, b"file-10", ROOT_INODE, b"new", 9);
        let _ = fs.rename(dir, b"sub", ROOT_INODE, b"sub", 9);
        if let Ok(gone) = fs.unlink(dir, b"file-11", false, 9) {
            let _ = fs.release(gone.ino);
        }
        let _ = fs.unlink(dir, b"another", true, 9);
    }
    if let Ok(Some((ino, _))) = fs.lookup(ROOT_INODE, b"sparse") {
        let _ = fs.write(ino, 7 * BLOCK as u64 + 5, &[3; 5000], 9);
        let _ = fs.truncate(ino, 20 * BLOCK as u64 + 1, 9);
        let _ = fs.truncate(ino, 0, 9);
    }
    let _ = fs.unlink(ROOT_INODE, b"journaled", true, 9);
    let _ = fs.sync();
    let _ = fs.checkpoint();
    let _ = fs.check();
});

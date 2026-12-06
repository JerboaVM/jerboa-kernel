//! A history for a file system, and a list of what it must hold after.
//!
//! `history DIR`: files made, grown, cut, renamed, replaced, removed and
//! given second names, a file with a hole, links, and some thousands of
//! small files of which a third stay. `DIR/MANIFEST` then has a line for
//! each thing left: its kind, its size, a sum of its bytes (FNV-1a) and
//! its path under DIR; for a link the "size" is the length of where it
//! leads and the sum is of that text.
//!
//! It is run on the C kernel to make a TFS file system that a kernel has
//! written to, which the converter's tests read
//! (`tools/burrow/tests/fixtures`). It uses only the standard library
//! and passes on Linux as it is. The last line is `history: ok`.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|n| (n % 251) as u8 ^ seed).collect()
}

fn list(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = path
            .strip_prefix(root)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let meta = fs::symlink_metadata(&path).unwrap();
        if name == "MANIFEST" {
            continue;
        }
        if meta.is_dir() {
            out.push(format!("d 0 0 {name}"));
            list(root, &path, out);
        } else if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).unwrap();
            let target = target.to_str().unwrap();
            out.push(format!(
                "l {} {:016x} {name}",
                target.len(),
                fnv(target.as_bytes())
            ));
        } else if meta.is_file() {
            let bytes = fs::read(&path).unwrap();
            out.push(format!("- {} {:016x} {name}", bytes.len(), fnv(&bytes)));
        }
    }
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_else(|| "/work".into());
    let dir = Path::new(&arg);
    fs::create_dir_all(dir.join("a/b/c")).unwrap();
    fs::write(dir.join("a/small"), "small\n").unwrap();

    // A hole of a megabyte between two words.
    let mut sparse = File::create(dir.join("sparse")).unwrap();
    sparse.write_all(b"head").unwrap();
    sparse.seek(SeekFrom::Start((1 << 20) + 123)).unwrap();
    sparse.write_all(b"tail").unwrap();
    drop(sparse);

    // Appended to, a line at a time, durable now and then.
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("log"))
        .unwrap();
    for n in 0..200u32 {
        log.write_all(format!("{n:063}\n").as_bytes()).unwrap();
        if n % 50 == 49 {
            log.sync_all().unwrap();
        }
    }
    drop(log);

    fs::write(dir.join("cut"), pattern(100_000, 1)).unwrap();
    OpenOptions::new()
        .write(true)
        .open(dir.join("cut"))
        .unwrap()
        .set_len(33_333)
        .unwrap();
    fs::write(dir.join("grown"), b"ten bytes!").unwrap();
    OpenOptions::new()
        .write(true)
        .open(dir.join("grown"))
        .unwrap()
        .set_len(50_000)
        .unwrap();
    fs::write(dir.join("over"), vec![b'a'; 20_000]).unwrap();
    OpenOptions::new()
        .write(true)
        .open(dir.join("over"))
        .unwrap()
        .write_all_at(&[b'b'; 2000], 5000)
        .unwrap();

    fs::write(dir.join("a/b/old"), pattern(7000, 2)).unwrap();
    fs::rename(dir.join("a/b/old"), dir.join("a/moved")).unwrap();
    fs::write(dir.join("first"), "the first\n").unwrap();
    fs::write(dir.join("second"), "the second\n").unwrap();
    fs::rename(dir.join("second"), dir.join("first")).unwrap();
    fs::write(dir.join("gone"), pattern(9000, 3)).unwrap();
    fs::remove_file(dir.join("gone")).unwrap();
    fs::create_dir_all(dir.join("emptied/inner")).unwrap();
    fs::remove_dir(dir.join("emptied/inner")).unwrap();
    fs::create_dir(dir.join("away")).unwrap();
    fs::write(dir.join("away/with-it"), "moved with its directory\n").unwrap();
    fs::rename(dir.join("away"), dir.join("a/b/c/here")).unwrap();

    // Some kernels have no second names for a file: said, not hidden.
    match fs::hard_link(dir.join("a/small"), dir.join("a/b/c/same")) {
        Ok(()) => println!("note: a second name was made"),
        Err(e) => println!("note: no second name: {e}"),
    }
    std::os::unix::fs::symlink("a/small", dir.join("link")).unwrap();
    std::os::unix::fs::symlink("/nowhere/at/all", dir.join("dangling")).unwrap();
    match std::os::unix::net::UnixListener::bind(dir.join("sock")) {
        Ok(_) => println!("note: a socket was bound"),
        Err(e) => println!("note: no socket: {e}"),
    }

    // Enough small files, made and mostly removed, that what records
    // them is long.
    fs::create_dir(dir.join("many")).unwrap();
    for n in 0..3000usize {
        fs::write(dir.join(format!("many/n{n:04}")), pattern(n % 97, n as u8)).unwrap();
    }
    for n in (0..3000usize).filter(|n| n % 3 != 0) {
        fs::remove_file(dir.join(format!("many/n{n:04}"))).unwrap();
    }

    let mut lines = Vec::new();
    list(dir, dir, &mut lines);
    let mut manifest = File::create(dir.join("MANIFEST")).unwrap();
    for line in &lines {
        writeln!(manifest, "{line}").unwrap();
    }
    manifest.sync_all().unwrap();
    println!("history: {} entries", lines.len());
    println!("history: ok");
}

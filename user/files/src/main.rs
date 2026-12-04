//! Files and directories, through the standard library and so through the
//! system calls a real program uses.
//!
//! Every check prints a line; the last line is `files: ok`. The program
//! works in the directory given as its first argument (default `/work`)
//! and leaves `persist.txt` there for whoever looks at the disk afterwards.
//! It passes on Linux as it is.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const EINVAL: i32 = 22;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const ENAMETOOLONG: i32 = 36;
const ENOTEMPTY: i32 = 39;
const ELOOP: i32 = 40;

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

fn check(what: &str, ok: bool) {
    if ok {
        println!("ok: {what}");
    } else {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
}

fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn os_error<T>(result: std::io::Result<T>) -> Option<i32> {
    result.err().and_then(|e| e.raw_os_error())
}

fn contents(root: &Path) {
    let path = root.join("a.txt");
    fs::write(&path, b"hello, disk\n").unwrap();
    check("a file holds what was written", fs::read(&path).unwrap() == b"hello, disk\n");
    check("its size is the bytes written", fs::metadata(&path).unwrap().len() == 12);

    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(b"more\n").unwrap();
    drop(f);
    check("an append goes to the end", fs::read(&path).unwrap() == b"hello, disk\nmore\n");

    let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
    f.seek(SeekFrom::Start(7)).unwrap();
    f.write_all(b"DISK").unwrap();
    check("a seek reports the position", f.stream_position().unwrap() == 11);
    check("a seek from the end counts back", f.seek(SeekFrom::End(-5)).unwrap() == 12);
    let mut rest = String::new();
    f.read_to_string(&mut rest).unwrap();
    check("a read continues from the position", rest == "more\n");
    let mut four = [0u8; 4];
    f.read_exact_at(&mut four, 7).unwrap();
    check("a positioned read leaves the position alone", &four == b"DISK" && f.stream_position().unwrap() == 17);
    f.write_all_at(b"!", 40).unwrap();
    let all = fs::read(&path).unwrap();
    check(
        "a write past the end leaves zeros between",
        all.len() == 41 && all[17..40].iter().all(|b| *b == 0) && all[40] == b'!',
    );

    f.set_len(5).unwrap();
    check("a file is cut", fs::read(&path).unwrap() == b"hello");
    f.set_len(5000).unwrap();
    let all = fs::read(&path).unwrap();
    check("a file grown by its length reads zeros", all.len() == 5000 && all[5..].iter().all(|b| *b == 0));
    check("a read at the end returns nothing", f.read_at(&mut four, 5000).unwrap() == 0);
}

fn big(root: &Path) {
    let path = root.join("big");
    let data = pattern(8 << 20 | 4321, 7);
    let mut f = File::create(&path).unwrap();
    // Writes of sizes that share no factor with a block.
    let mut at = 0;
    let mut size = 1;
    while at < data.len() {
        let n = size.min(data.len() - at);
        f.write_all(&data[at..at + n]).unwrap();
        at += n;
        size = size * 3 % 200_003 + 1;
    }
    f.sync_all().unwrap();
    drop(f);
    let mut back = Vec::new();
    let mut f = File::open(&path).unwrap();
    let mut buf = vec![0u8; 77_777];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        back.extend_from_slice(&buf[..n]);
    }
    check("eight megabytes come back as written", back == data);

    // Overwrites in the middle, across block edges.
    let f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let patch = pattern(10_000, 8);
    f.write_all_at(&patch, 4096 * 300 - 17).unwrap();
    let mut got = vec![0u8; 10_040];
    f.read_exact_at(&mut got, 4096 * 300 - 37).unwrap();
    check(
        "an overwrite in the middle changes only its bytes",
        got[..20] == data[4096 * 300 - 37..4096 * 300 - 17]
            && got[20..10_020] == patch[..]
            && got[10_020..] == data[4096 * 300 - 17 + 10_000..4096 * 300 - 17 + 10_020],
    );

    // A file with a hole.
    let sparse = root.join("sparse");
    let f = File::create(&sparse).unwrap();
    f.write_all_at(b"end", 3 << 20).unwrap();
    let meta = fs::metadata(&sparse).unwrap();
    check("a hole takes no space", meta.len() == (3 << 20) + 3 && meta.blocks() < 64);
    let all = fs::read(&sparse).unwrap();
    check("a hole reads as zeros", all[..3 << 20].iter().all(|b| *b == 0) && &all[3 << 20..] == b"end");

    // SAFETY: a private read-only mapping of a file this program wrote.
    unsafe {
        let f = File::open(&path).unwrap();
        let len = 64 * 1024;
        let map = mmap(std::ptr::null_mut(), len, 1, 2, std::os::fd::AsRawFd::as_raw_fd(&f), 4096);
        let ok = map as isize != -1 && std::slice::from_raw_parts(map.cast::<u8>(), len) == &data[4096..4096 + len];
        check("a mapped file shows the file's bytes", ok);
        munmap(map, len);
    }
}

fn names(root: &Path) {
    let dir = root.join("d/e/f");
    fs::create_dir_all(&dir).unwrap();
    check("directories nest", dir.is_dir() && fs::metadata(root.join("d")).unwrap().nlink() == 3);
    for name in ["one", "two", "three"] {
        fs::write(dir.join(name), name).unwrap();
    }
    fs::create_dir(dir.join("sub")).unwrap();
    let mut seen: Vec<(String, bool)> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.file_name().into_string().unwrap(), e.file_type().unwrap().is_dir())
        })
        .collect();
    seen.sort();
    let want = [("one", false), ("sub", true), ("three", false), ("two", false)];
    check(
        "a directory lists its entries with their types",
        seen.iter().map(|(n, d)| (n.as_str(), *d)).eq(want),
    );

    // Many entries: several directory blocks, removed in another order.
    let many = root.join("many");
    fs::create_dir(&many).unwrap();
    for i in 0..600 {
        fs::write(many.join(format!("file-with-a-longer-name-{i:04}")), [i as u8]).unwrap();
    }
    check("six hundred entries are all listed", fs::read_dir(&many).unwrap().count() == 600);
    for i in (0..600).filter(|i| i % 3 != 0) {
        fs::remove_file(many.join(format!("file-with-a-longer-name-{i:04}"))).unwrap();
    }
    let left: Vec<_> = fs::read_dir(&many).unwrap().map(|e| e.unwrap().file_name()).collect();
    check(
        "after removing two thirds the rest are there",
        left.len() == 200 && fs::read(many.join("file-with-a-longer-name-0300")).unwrap() == [44],
    );

    fs::rename(dir.join("one"), dir.join("uno")).unwrap();
    check("a renamed file answers to the new name only", !dir.join("one").exists() && fs::read(dir.join("uno")).unwrap() == b"one");
    fs::rename(dir.join("two"), dir.join("uno")).unwrap();
    check("a rename replaces what had the name", fs::read(dir.join("uno")).unwrap() == b"two" && !dir.join("two").exists());
    fs::rename(root.join("d/e"), root.join("moved")).unwrap();
    check(
        "a renamed directory takes its contents along",
        fs::read(root.join("moved/f/three")).unwrap() == b"three" && fs::metadata(root.join("d")).unwrap().nlink() == 2,
    );
    check(
        "a directory cannot move into itself",
        os_error(fs::rename(root.join("moved"), root.join("moved/f/inside"))) == Some(EINVAL),
    );

    let target = root.join("moved/f/three");
    fs::hard_link(&target, root.join("hard")).unwrap();
    let meta = fs::metadata(root.join("hard")).unwrap();
    check("a hard link is the same file", meta.nlink() == 2 && meta.ino() == fs::metadata(&target).unwrap().ino());
    std::os::unix::fs::symlink("moved/f/three", root.join("soft")).unwrap();
    check(
        "a symbolic link leads to its target",
        fs::read(root.join("soft")).unwrap() == b"three" && fs::read_link(root.join("soft")).unwrap() == Path::new("moved/f/three"),
    );
    check("the link itself is a link", fs::symlink_metadata(root.join("soft")).unwrap().file_type().is_symlink());
    std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
    check(
        "a link to nothing is not found, but is there",
        fs::read(root.join("dangling")).unwrap_err().kind() == ErrorKind::NotFound && fs::symlink_metadata(root.join("dangling")).is_ok(),
    );
    std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
    check("a link to itself is a loop", os_error(fs::read(root.join("loop"))) == Some(ELOOP));
    std::os::unix::fs::symlink("moved", root.join("dirlink")).unwrap();
    check("a link to a directory is walked through", fs::read(root.join("dirlink/f/uno")).unwrap() == b"two");
}

fn removal(root: &Path) {
    let path = root.join("doomed");
    let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
    f.write_all(&pattern(100_000, 3)).unwrap();
    fs::remove_file(&path).unwrap();
    check("a removed file has no name", !path.exists());
    f.write_all(b"still here").unwrap();
    let mut back = Vec::new();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.read_to_end(&mut back).unwrap();
    check(
        "an open file outlives its name",
        back.len() == 100_010 && back[..100_000] == pattern(100_000, 3)[..] && f.metadata().unwrap().nlink() == 0,
    );
    drop(f);

    check("a directory with entries is not removed", os_error(fs::remove_dir(root.join("moved"))) == Some(ENOTEMPTY));
    check("a file is not a directory to remove", os_error(fs::remove_dir(root.join("hard"))) == Some(ENOTDIR));
    // Linux says EISDIR; POSIX allows EPERM.
    check(
        "a directory is not a file to remove",
        matches!(os_error(fs::remove_file(root.join("moved"))), Some(EISDIR | 1)),
    );
    fs::remove_dir_all(root.join("moved")).unwrap();
    check("a tree is removed", !root.join("moved").exists() && fs::metadata(root.join("hard")).unwrap().nlink() == 1);
}

fn errors(root: &Path) {
    check("a missing file is not found", fs::read(root.join("missing")).unwrap_err().kind() == ErrorKind::NotFound);
    check("a missing directory on the way is not found", File::create(root.join("missing/x")).unwrap_err().kind() == ErrorKind::NotFound);
    check(
        "create_new refuses a name in use",
        OpenOptions::new().write(true).create_new(true).open(root.join("a.txt")).unwrap_err().kind() == ErrorKind::AlreadyExists,
    );
    check("mkdir refuses a name in use", fs::create_dir(root.join("a.txt")).unwrap_err().kind() == ErrorKind::AlreadyExists);
    check("a directory is not opened for writing", os_error(OpenOptions::new().write(true).open(root)) == Some(EISDIR));
    check("a file is not a directory on the way", os_error(fs::read(root.join("a.txt/x"))) == Some(ENOTDIR));
    check("a name of 256 bytes is too long", os_error(File::create(root.join("n".repeat(256)))) == Some(ENAMETOOLONG));
    check("a name of 255 bytes is not", File::create(root.join("n".repeat(255))).is_ok());
    check("reading a directory as a file fails", os_error(fs::read(root)) == Some(EISDIR));
    let read_only = OpenOptions::new().read(true).custom_flags(0).open(root.join("a.txt")).unwrap();
    check("a file opened for reading is not written", (&read_only).write(b"x").is_err());
}

fn attributes(root: &Path) {
    let path = root.join("a.txt");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    check("chmod changes the permission bits", fs::metadata(&path).unwrap().permissions().mode() & 0o7777 == 0o640);
    let when = SystemTime::UNIX_EPOCH + Duration::new(1_600_000_000, 123_000_000);
    File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
    check("a modification time can be set", fs::metadata(&path).unwrap().modified().unwrap() == when);
    let before = SystemTime::now();
    fs::write(&path, b"again").unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    check("a write stamps the file with the time", modified >= before - Duration::from_secs(2) && modified <= SystemTime::now() + Duration::from_secs(2));

    let old = std::env::current_dir().unwrap();
    std::env::set_current_dir(root.join("d")).unwrap();
    fs::write("relative", b"here").unwrap();
    check("a relative name starts at the working directory", fs::read(root.join("d/relative")).unwrap() == b"here");
    check("the working directory has a path", std::env::current_dir().unwrap() == root.join("d").canonicalize().unwrap());
    check("`..` leads up", fs::read("../a.txt").unwrap() == b"again");
    std::env::set_current_dir(old).unwrap();
}

fn threads(root: &Path) {
    let shared = root.join("shared.log");
    File::create(&shared).unwrap();
    let workers: Vec<_> = (0..4)
        .map(|t| {
            let (root, shared) = (root.to_path_buf(), shared.clone());
            std::thread::spawn(move || {
                let dir = root.join(format!("t{t}"));
                fs::create_dir(&dir).unwrap();
                let mut log = OpenOptions::new().append(true).open(&shared).unwrap();
                for i in 0..150 {
                    let path = dir.join(format!("f{i}"));
                    fs::write(&path, pattern(1000 + i * 37, (t * 1000 + i) as u64)).unwrap();
                    log.write_all(format!("thread {t} wrote file {i:03}\n").as_bytes()).unwrap();
                    if i % 3 == 0 {
                        fs::rename(&path, dir.join(format!("g{i}"))).unwrap();
                    }
                }
                (0..150).all(|i| {
                    let name = if i % 3 == 0 { format!("g{i}") } else { format!("f{i}") };
                    fs::read(dir.join(name)).unwrap() == pattern(1000 + i * 37, (t * 1000 + i) as u64)
                })
            })
        })
        .collect();
    check("four threads each keep their own files", workers.into_iter().all(|w| w.join().unwrap()));
    let log = fs::read_to_string(&shared).unwrap();
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort();
    lines.dedup();
    check(
        "appends from four threads never overlap",
        log.len() == 600 * 24 && lines.len() == 600 && lines.iter().all(|l| l.starts_with("thread ")),
    );
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "/work".into()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    if let Ok(fixture) = fs::read("/fixture/hello.txt") {
        check("a file put in the image by the host is read", fixture == b"hello from the host\n");
        let big = fs::read("/fixture/pattern.bin").unwrap();
        check("so is a larger one", big == pattern(1 << 20 | 5, 99));
        check("and a link among them", fs::read_link("/fixture/link").unwrap() == Path::new("hello.txt"));
    }
    contents(&root);
    big(&root);
    names(&root);
    removal(&root);
    errors(&root);
    attributes(&root);
    threads(&root);
    // For whoever reads the disk after the VM is gone.
    fs::write(root.join("persist.txt"), "written by the guest\n".repeat(1000)).unwrap();
    println!("files: ok");
}

//! Folders of the host mounted on paths the image never had.
//!
//! `shares WRITABLE READONLY`: two folders, as the harness makes them:
//! `seed.txt` with the folder's tag, `bulk.bin`, `to-remove.txt`, the
//! directory `sub` and three links. The root holds `/fixture/hello.txt`.
//! The program leaves `made/` in the first for the host to find.
//!
//! Every check prints a line; the last line is `shares: ok`.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// The same on both architectures.
const ENOENT: i32 = 2;
const EACCES: i32 = 13;
const EBUSY: i32 = 16;
const EEXIST: i32 = 17;
const EXDEV: i32 = 18;
const ENODEV: i32 = 19;
const EROFS: i32 = 30;
const ENOTEMPTY: i32 = 39;

unsafe extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
}

fn ok(what: &str) {
    println!("ok: {what}");
}

fn code<T>(result: std::io::Result<T>) -> Option<i32> {
    result.err().and_then(|e| e.raw_os_error())
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (rw, ro) = (Path::new(&args[1]), Path::new(&args[2]));
    fs::create_dir_all("/work").unwrap();

    // The image has neither path: the kernel made them.
    let root = fs::metadata("/").unwrap();
    let (a, b) = (fs::metadata(rw).unwrap(), fs::metadata(ro).unwrap());
    assert!(a.is_dir() && b.is_dir());
    assert!(root.dev() != a.dev() && a.dev() != b.dev() && root.dev() != b.dev());
    ok("each folder is a directory with a device of its own");

    let seed = |dir: &Path| fs::read_to_string(dir.join("seed.txt")).unwrap();
    assert_eq!(seed(rw), "data\n");
    assert_eq!(seed(ro), "fixed\n");
    let there = [
        "beside",
        "bulk.bin",
        "seed.txt",
        "sub",
        "to-remove.txt",
        "to-root",
    ];
    assert_eq!(names(rw), there);
    assert_eq!(names(ro), there);
    assert_eq!(names(&rw.join("sub")), ["climbs", "inner.txt"]);
    let bulk = fs::read(rw.join("bulk.bin")).unwrap();
    assert_eq!(bulk.len(), 700_000);
    assert!(
        bulk.iter()
            .enumerate()
            .all(|(n, b)| *b == (n as u32 % 241) as u8)
    );
    ok("what the host put in each folder is there, and is listed");

    let parent = rw.parent().unwrap();
    assert!(names(parent).contains(&rw.file_name().unwrap().to_str().unwrap().to_string()));
    for up in [rw.join(".."), rw.join("sub/../..")] {
        let (up, parent) = (fs::metadata(up).unwrap(), fs::metadata(parent).unwrap());
        assert_eq!((up.ino(), up.dev()), (parent.ino(), parent.dev()));
    }
    assert_eq!(fs::canonicalize(rw.join("sub/..")).unwrap(), rw);
    ok("`..` leaves a folder by the directory it is mounted on");

    // Files.
    fs::create_dir_all(rw.join("made/deeper")).unwrap();
    let data: Vec<u8> = (0..3_000_000u32).map(|n| (n % 239) as u8).collect();
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(rw.join("made/big.bin"))
        .unwrap();
    // Pieces of sizes that are no multiple of anything.
    for piece in data.chunks(123_457) {
        f.write_all(piece).unwrap();
    }
    f.sync_all().unwrap();
    assert_eq!(f.metadata().unwrap().len(), 3_000_000);
    let mut back = Vec::new();
    f.seek(SeekFrom::Start(2_500_001)).unwrap();
    f.read_to_end(&mut back).unwrap();
    assert!(back == data[2_500_001..]);
    let mut some = [0u8; 5000];
    f.read_exact_at(&mut some, 1_234_567).unwrap();
    assert!(some == data[1_234_567..1_239_567]);
    assert_eq!(f.read_at(&mut some, 3_000_000).unwrap(), 0);
    drop(f);
    assert!(fs::read(rw.join("made/big.bin")).unwrap() == data);
    let open = || fs::File::open(rw.join("made/big.bin")).unwrap();
    let (one, two) = (open(), open());
    one.lock().unwrap();
    assert!(
        two.try_lock().is_err(),
        "a lock is the file's, not the open's"
    );
    drop(one);
    two.try_lock().unwrap();
    drop(two);
    assert_eq!(
        code(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(rw.join("made/big.bin"))
        ),
        Some(EEXIST)
    );
    assert_eq!(code(fs::File::open(rw.join("made/none"))), Some(ENOENT));
    assert_eq!(code(fs::File::open(rw.join("none/none"))), Some(ENOENT));

    fs::write(rw.join("made/cut.bin"), vec![7u8; 5000]).unwrap();
    let f = OpenOptions::new()
        .write(true)
        .open(rw.join("made/cut.bin"))
        .unwrap();
    f.set_len(1234).unwrap();
    drop(f);
    assert_eq!(fs::read(rw.join("made/cut.bin")).unwrap(), vec![7u8; 1234]);
    let mut f = OpenOptions::new()
        .append(true)
        .open(rw.join("made/cut.bin"))
        .unwrap();
    f.write_all(b"tail").unwrap();
    drop(f);
    let cut = fs::read(rw.join("made/cut.bin")).unwrap();
    assert_eq!((cut.len(), &cut[1234..]), (1238, &b"tail"[..]));
    // `O_TRUNC` empties it; the host is to find 1234 bytes.
    fs::write(rw.join("made/cut.bin"), vec![9u8; 1234]).unwrap();

    fs::remove_file(rw.join("to-remove.txt")).unwrap();
    assert_eq!(
        code(fs::remove_file(rw.join("to-remove.txt"))),
        Some(ENOENT)
    );
    assert_eq!(code(fs::metadata(rw.join("to-remove.txt"))), Some(ENOENT));
    ok("files are made, written, read at any place, cut and removed");

    // Directories.
    fs::create_dir(rw.join("made/d1")).unwrap();
    assert_eq!(code(fs::create_dir(rw.join("made/d1"))), Some(EEXIST));
    for n in 0..40 {
        fs::write(rw.join(format!("made/d1/file-{n:02}")), format!("{n}")).unwrap();
    }
    let listed = names(&rw.join("made/d1"));
    assert_eq!(listed.len(), 40);
    assert_eq!(
        (listed[0].as_str(), listed[39].as_str()),
        ("file-00", "file-39")
    );
    assert_eq!(code(fs::remove_dir(rw.join("made/d1"))), Some(ENOTEMPTY));
    fs::rename(rw.join("made/d1"), rw.join("made/deeper/d2")).unwrap();
    assert_eq!(code(fs::metadata(rw.join("made/d1"))), Some(ENOENT));
    assert_eq!(
        fs::read_to_string(rw.join("made/deeper/d2/file-07")).unwrap(),
        "7"
    );
    // A rename onto a file that is there replaces it.
    fs::rename(
        rw.join("made/deeper/d2/file-01"),
        rw.join("made/deeper/d2/file-02"),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(rw.join("made/deeper/d2/file-02")).unwrap(),
        "1"
    );
    fs::remove_dir_all(rw.join("made/deeper/d2")).unwrap();
    assert_eq!(names(&rw.join("made/deeper")), [""; 0]);
    ok("directories are made, listed, renamed and removed");

    // Links: the host never follows one; the guest does, in its own view.
    assert_eq!(fs::read_to_string(rw.join("beside")).unwrap(), "data\n");
    assert!(
        fs::symlink_metadata(rw.join("beside"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(rw.join("beside")).unwrap(),
        Path::new("seed.txt")
    );
    let hello = "hello from the host\n";
    assert_eq!(fs::read_to_string(rw.join("to-root")).unwrap(), hello);
    assert_eq!(fs::read_to_string(rw.join("sub/climbs")).unwrap(), hello);
    assert_eq!(fs::read_to_string(ro.join("sub/climbs")).unwrap(), hello);
    std::os::unix::fs::symlink("../seed.txt", rw.join("made/up")).unwrap();
    assert_eq!(fs::read_to_string(rw.join("made/up")).unwrap(), "data\n");
    std::os::unix::fs::symlink(rw.join("sub"), "/work/into").unwrap();
    assert_eq!(
        fs::read_to_string("/work/into/inner.txt").unwrap(),
        "inner\n"
    );
    fs::hard_link(rw.join("seed.txt"), rw.join("made/same")).unwrap();
    assert_eq!(
        fs::metadata(rw.join("made/same")).unwrap().ino(),
        fs::metadata(rw.join("seed.txt")).unwrap().ino()
    );
    fs::remove_file(rw.join("made/same")).unwrap();
    fs::remove_file(rw.join("made/up")).unwrap();
    ok("links are followed inside the folder, to the root and up out of it");

    fs::write(rw.join("made/stay"), "here").unwrap();
    for to in [Path::new("/work/moved"), &ro.join("moved")] {
        assert_eq!(
            code(fs::rename(rw.join("made/stay"), to)),
            Some(EXDEV),
            "rename to {to:?}"
        );
        assert_eq!(
            code(fs::hard_link(rw.join("made/stay"), to)),
            Some(EXDEV),
            "link to {to:?}"
        );
    }
    fs::write("/work/outside", "out").unwrap();
    assert_eq!(
        code(fs::rename("/work/outside", rw.join("made/in"))),
        Some(EXDEV)
    );
    assert_eq!(fs::read_to_string(rw.join("made/stay")).unwrap(), "here");
    fs::remove_file(rw.join("made/stay")).unwrap();
    ok("a rename or a link out of a folder is refused");

    for point in [rw, ro] {
        assert_eq!(code(fs::remove_dir(point)), Some(EBUSY), "rmdir {point:?}");
        assert_eq!(
            code(fs::rename(point, "/work/gone")),
            Some(EBUSY),
            "rename {point:?}"
        );
    }
    assert_eq!(seed(ro), "fixed\n");
    ok("a mount point is not removed or renamed");

    std::env::set_current_dir(rw.join("sub")).unwrap();
    assert_eq!(std::env::current_dir().unwrap(), rw.join("sub"));
    assert_eq!(fs::read_to_string("inner.txt").unwrap(), "inner\n");
    assert_eq!(fs::read_to_string("../seed.txt").unwrap(), "data\n");
    let up = "../".repeat(rw.components().count());
    assert_eq!(
        fs::read_to_string(format!("{up}fixture/hello.txt")).unwrap(),
        hello
    );
    std::env::set_current_dir("/").unwrap();
    ok("the working directory can be in a folder");

    // A mapping is a copy: a folder of the host has no pages to share.
    let f = fs::File::open(rw.join("bulk.bin")).unwrap();
    let len = 700_000usize.next_multiple_of(4096);
    // PROT_READ, MAP_PRIVATE.
    let map = unsafe { mmap(std::ptr::null_mut(), len, 1, 2, f.as_raw_fd(), 4096) };
    assert!(map as isize != -1);
    let mapped = unsafe { std::slice::from_raw_parts(map, len) };
    assert!(mapped[..700_000 - 4096] == bulk[4096..]);
    assert!(mapped[700_000 - 4096..].iter().all(|b| *b == 0));
    assert_eq!(unsafe { munmap(map, len) }, 0);
    // MAP_SHARED.
    let map = unsafe { mmap(std::ptr::null_mut(), len, 1, 1, f.as_raw_fd(), 0) };
    assert_eq!(map as isize, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(ENODEV));
    ok("a file is mapped privately, and not shared");

    let path = rw.join("made/big.bin");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let f = OpenOptions::new().write(true).open(&path).unwrap();
    f.set_modified(then).unwrap();
    drop(f);
    let meta = fs::metadata(&path).unwrap();
    assert_eq!((meta.mtime(), meta.len()), (1_600_000_000, 3_000_000));
    assert!(meta.is_file() && meta.nlink() == 1);
    ok("attributes and sizes are the host's");

    // Read-only: everything is read, nothing changes.
    let refused = |result: Option<i32>, what: &str| {
        assert!(
            matches!(result, Some(EROFS) | Some(EACCES)),
            "{what}: {result:?}"
        );
    };
    refused(code(fs::File::create(ro.join("new"))), "create");
    refused(code(fs::create_dir(ro.join("newdir"))), "mkdir");
    refused(code(fs::remove_file(ro.join("to-remove.txt"))), "unlink");
    refused(
        code(fs::rename(ro.join("seed.txt"), ro.join("moved"))),
        "rename",
    );
    refused(
        code(std::os::unix::fs::symlink("seed.txt", ro.join("l"))),
        "symlink",
    );
    refused(
        code(fs::set_permissions(
            ro.join("seed.txt"),
            fs::Permissions::from_mode(0o600),
        )),
        "chmod",
    );
    // A host may let a file be opened for writing and refuse the write.
    match OpenOptions::new().write(true).open(ro.join("seed.txt")) {
        Ok(mut f) => refused(code(f.write_all(b"x")), "write"),
        Err(e) => refused(e.raw_os_error(), "open for writing"),
    }
    assert_eq!(seed(ro), "fixed\n");
    ok("a read-only folder refuses every change");

    let mut f = fs::File::create(rw.join("made/deeper/left.txt")).unwrap();
    writeln!(f, "the guest was in data").unwrap();
    f.sync_all().unwrap();
    println!("shares: ok");
}

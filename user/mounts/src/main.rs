//! Volumes mounted on paths the image never had.
//!
//! `mounts OUTER INNER`: two volumes, the second on a path inside the
//! first. Each holds `seed.txt`, put there by the host with the volume's
//! label in it. The root holds `/fixture/hello.txt`. The program leaves
//! `left.txt` in each volume for the host to find afterwards.
//!
//! Every check prints a line; the last line is `mounts: ok`.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// `EXDEV` and `EBUSY`, the same on both architectures.
const EXDEV: i32 = 18;
const EBUSY: i32 = 16;

fn ok(what: &str) {
    println!("ok: {what}");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (outer, inner) = (Path::new(&args[1]), Path::new(&args[2]));

    fs::create_dir_all("/work").unwrap();

    // The image has neither path: the kernel made them.
    let root = fs::metadata("/").unwrap();
    let (o, i) = (fs::metadata(outer).unwrap(), fs::metadata(inner).unwrap());
    assert!(o.is_dir() && i.is_dir());
    assert!(root.dev() != o.dev() && o.dev() != i.dev() && root.dev() != i.dev());
    ok("each volume is a directory with a device of its own");

    let seed = |dir: &Path| fs::read_to_string(dir.join("seed.txt")).unwrap();
    assert_eq!(seed(outer), "outer\n");
    assert_eq!(seed(inner), "inner\n");
    ok("what the host put in each volume is there");

    // The directories made for the mounts are ordinary ones above them.
    let parent = outer.parent().unwrap();
    let names: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(names.contains(&outer.file_name().unwrap().to_os_string()));
    assert_eq!(
        fs::metadata(outer.join("..")).unwrap().ino(),
        fs::metadata(parent).unwrap().ino()
    );
    assert_eq!(
        fs::metadata(outer.join("..")).unwrap().dev(),
        fs::metadata(parent).unwrap().dev()
    );
    assert_eq!(fs::canonicalize(inner.join("../..")).unwrap(), outer);
    ok("`..` leaves a volume by the directory it is mounted on");

    // Files, directories and renames inside a volume.
    for dir in [outer, inner] {
        fs::create_dir(dir.join("d")).unwrap();
        let mut f = fs::File::create(dir.join("d/a")).unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
        fs::rename(dir.join("d/a"), dir.join("b")).unwrap();
        let mut back = Vec::new();
        let mut f = fs::File::open(dir.join("b")).unwrap();
        f.seek(SeekFrom::Start(1000)).unwrap();
        f.read_to_end(&mut back).unwrap();
        assert!(back == data[1000..]);
        fs::remove_file(dir.join("b")).unwrap();
        fs::remove_dir(dir.join("d")).unwrap();
    }
    ok("files are written, renamed, read and removed in each volume");

    // Nothing moves or is linked from one volume to another.
    fs::write(outer.join("stay"), "here").unwrap();
    for to in [Path::new("/work/moved"), &inner.join("moved")] {
        let e = fs::rename(outer.join("stay"), to).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(EXDEV), "rename to {to:?}");
        let e = fs::hard_link(outer.join("stay"), to).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(EXDEV), "link to {to:?}");
    }
    assert_eq!(fs::read_to_string(outer.join("stay")).unwrap(), "here");
    fs::remove_file(outer.join("stay")).unwrap();
    ok("a rename or a link from one volume to another is refused");

    // A mount point is neither removed nor renamed.
    for point in [outer, inner] {
        let e = fs::remove_dir(point).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(EBUSY), "rmdir {point:?}");
        let e = fs::rename(point, "/work/gone").unwrap_err();
        assert_eq!(e.raw_os_error(), Some(EBUSY), "rename {point:?}");
    }
    assert_eq!(seed(inner), "inner\n");
    ok("a mount point is not removed or renamed");

    // The working directory in a volume, and paths that leave it.
    std::env::set_current_dir(inner).unwrap();
    assert_eq!(std::env::current_dir().unwrap(), inner);
    let up = "../".repeat(inner.strip_prefix(outer).unwrap().components().count());
    assert_eq!(
        fs::read_to_string(format!("{up}seed.txt")).unwrap(),
        "outer\n"
    );
    assert_eq!(fs::read_to_string("seed.txt").unwrap(), "inner\n");
    std::env::set_current_dir("/").unwrap();
    ok("the working directory can be in a volume, and relative paths leave it");

    // A link in a volume that names the root means the root of all.
    std::os::unix::fs::symlink("/fixture/hello.txt", inner.join("to-root")).unwrap();
    assert_eq!(
        fs::read_to_string(inner.join("to-root")).unwrap(),
        "hello from the host\n"
    );
    std::os::unix::fs::symlink(outer.join("seed.txt"), "/work/to-outer").unwrap();
    assert_eq!(fs::read_to_string("/work/to-outer").unwrap(), "outer\n");
    ok("links lead from a volume to the root and from the root into a volume");

    for (dir, label) in [(outer, "outer"), (inner, "inner")] {
        let mut f = fs::File::create(dir.join("left.txt")).unwrap();
        writeln!(f, "the guest was in {label}").unwrap();
    }
    // No sync: an orderly shutdown makes every volume durable.
    println!("mounts: ok");
}

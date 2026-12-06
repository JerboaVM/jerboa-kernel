//! The converter against TFS file systems the C kernel's own tools and
//! the C kernel itself made.
//!
//! `fixtures/made-by-the-c-mkfs.tfs` is a volume from `mkfs -l seeds`
//! with a small tree. `fixtures/written-by-the-c-kernel.tfs` is the root
//! partition of an image after the C kernel ran `user/history` on it:
//! files grown, cut, renamed, replaced and removed, a hole, two names
//! for one file, links, a socket, and `/work/MANIFEST`, the program's
//! own list of what it left with a sum of each file. Both are stored
//! without the zeros they end in.

use std::path::{Path, PathBuf};

use burrow::tfs::{Convert, Which, convert};
use jk_core::burrow::format::{S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};

/// A directory of this test's own, removed when it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("burrow-tfs-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    /// A fixture as the volume it was: with its zeros back.
    fn fixture(&self, name: &str) -> PathBuf {
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        let to = self.0.join(name);
        std::fs::copy(from, &to).unwrap();
        let file = std::fs::File::options().write(true).open(&to).unwrap();
        file.set_len(8 << 20).unwrap();
        to
    }

    /// A volume with this log after the first block.
    fn volume(&self, records: &[u8]) -> PathBuf {
        let mut image = vec![0u8; 64 * 512];
        let mut head = b"NVMTFS\x06\x01".to_vec();
        head.extend_from_slice(&[7; 16]);
        head.extend_from_slice(b"\0\x05\x01\x08\x01");
        image[..head.len()].copy_from_slice(&head);
        let mut second = b"NVMTFS\x06\x08\x02".to_vec();
        second.extend_from_slice(&[records.len() as u8, records.len() as u8]);
        second.extend_from_slice(records);
        second.push(1);
        image[512..512 + second.len()].copy_from_slice(&second);
        let path = self.0.join("made.tfs");
        std::fs::write(&path, image).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn read(image: &Path, path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    burrow::cat(&mut burrow::open(image).unwrap(), path, &mut out).unwrap();
    out
}

#[test]
fn a_volume_of_the_c_mkfs() {
    let scratch = Scratch::new("mkfs");
    let source = scratch.fixture("made-by-the-c-mkfs.tfs");
    let image = scratch.0.join("out.img");
    let done = convert(&source, &image, &Convert::default()).unwrap();
    assert_eq!(
        (
            done.files,
            done.directories,
            done.symlinks,
            done.links,
            done.bytes
        ),
        (3, 2, 1, 0, 70_020)
    );
    assert!(done.sockets.is_empty() && done.attributes.is_empty());

    let vol = burrow::tfs::open(&source, Which::Root).unwrap();
    assert_eq!(vol.label, b"seeds");
    assert_eq!(
        vol.manifest(),
        "(arguments:[/hello.txt one \"two words\"] environment:(HOME:/root) program:/hello.txt)"
    );

    // What the image said it ran is what the new one says: the program,
    // its arguments without its own name, its environment.
    let m = burrow::manifest_of(&image).unwrap().expect("a manifest");
    assert_eq!(m.program.as_deref(), Some("/hello.txt"));
    assert_eq!(m.args, ["one", "two words"]);
    assert_eq!(m.env, ["HOME=/root"]);
    assert_eq!((m.cwd, m.user, m.fork), (None, None, None));
    assert_eq!(done.program.as_deref(), Some("/hello.txt"));
    assert!(done.settings.is_empty(), "{:?}", done.settings);

    let mut fs = burrow::open(&image).unwrap();
    fs.check().unwrap();
    // The label and the UUID are the volume's: what finds it by either
    // still does.
    let sb = fs.superblock();
    assert_eq!(&sb.label[..6], b"seeds\0");
    assert_eq!(sb.uuid, vol.uuid);
    assert_eq!(read(&image, "/hello.txt"), b"hello from the host\n");
    assert_eq!(read(&image, "/empty"), b"");
    let data: Vec<u8> = (0..70_000u32).map(|n| (n * 7 % 256) as u8).collect();
    assert!(read(&image, "/dir/sub/data.bin") == data);
    let link = burrow::resolve(&mut fs, "/dir/up").unwrap();
    assert_eq!(fs.getattr(link).unwrap().mode & S_IFMT, S_IFLNK);
    assert_eq!(fs.readlink(link).unwrap(), b"../hello.txt");
}

#[test]
fn a_file_system_the_c_kernel_wrote() {
    let scratch = Scratch::new("kernel");
    let source = scratch.fixture("written-by-the-c-kernel.tfs");
    let image = scratch.0.join("out.img");
    let done = convert(&source, &image, &Convert::default()).unwrap();
    assert_eq!(done.sockets, ["/work/sock"]);
    assert_eq!(done.links, 1);
    assert!(done.attributes.is_empty());

    let mut fs = burrow::open(&image).unwrap();
    fs.check().unwrap();
    // The program's own list of what it left, with a sum of each file.
    let manifest = String::from_utf8(read(&image, "/work/MANIFEST")).unwrap();
    let mut seen = 0;
    for line in manifest.lines() {
        let mut fields = line.splitn(4, ' ');
        let (kind, size, sum, name) = (
            fields.next().unwrap(),
            fields.next().unwrap().parse::<u64>().unwrap(),
            u64::from_str_radix(fields.next().unwrap(), 16).unwrap(),
            fields.next().unwrap(),
        );
        let path = format!("/work/{name}");
        let ino = burrow::resolve(&mut fs, &path).unwrap();
        let inode = fs.getattr(ino).unwrap();
        match kind {
            "d" => assert_eq!(inode.mode & S_IFMT, S_IFDIR, "{path}"),
            "l" => {
                let target = fs.readlink(ino).unwrap();
                assert_eq!((target.len() as u64, fnv(&target)), (size, sum), "{path}");
            }
            "-" => {
                assert_eq!(inode.mode & S_IFMT, S_IFREG, "{path}");
                let bytes = read(&image, &path);
                assert_eq!((bytes.len() as u64, fnv(&bytes)), (size, sum), "{path}");
            }
            other => panic!("{path}: a kind the list does not have: {other}"),
        }
        seen += 1;
    }
    // A third of three thousand, and the rest of what the program made.
    assert_eq!(seen, 1018);
    // What it removed is not there, and the hole is a hole.
    let mut fs = burrow::open(&image).unwrap();
    assert!(burrow::resolve(&mut fs, "/work/gone").is_err());
    assert!(burrow::resolve(&mut fs, "/work/many/n0001").is_err());
    assert!(burrow::resolve(&mut fs, "/work/sock").is_err());
    let sparse = burrow::resolve(&mut fs, "/work/sparse").unwrap();
    let inode = fs.getattr(sparse).unwrap();
    assert_eq!(inode.size, (1 << 20) + 127);
    assert!(inode.blocks <= 2, "the hole took {} blocks", inode.blocks);
    // Two names, one file.
    let (a, b) = (
        burrow::resolve(&mut fs, "/work/a/small").unwrap(),
        burrow::resolve(&mut fs, "/work/a/b/c/same").unwrap(),
    );
    assert_eq!(a, b);
    assert_eq!(fs.getattr(a).unwrap().nlink, 2);
    // The program the C kernel ran, which it had marked read-only.
    let program = burrow::resolve(&mut fs, "/history").unwrap();
    assert_eq!(fs.getattr(program).unwrap().mode & 0o7777, 0o555);
}

#[test]
fn a_source_that_is_damaged_leaves_no_image() {
    let scratch = Scratch::new("damaged");
    let image = scratch.0.join("out.img");
    let refused = |source: &Path, how: &Convert| {
        let e = convert(source, &image, how).unwrap_err();
        assert!(!image.exists(), "an image was left after: {e}");
        e
    };
    // Cut short: files it names are past its end.
    let source = scratch.fixture("made-by-the-c-mkfs.tfs");
    std::fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_len(1 << 20)
        .unwrap();
    let e = refused(&source, &Convert::default());
    assert!(e.contains("damaged") || e.contains("no TFS"), "{e}");
    // A byte of the log changed into a record nobody knows.
    let source = scratch.fixture("made-by-the-c-mkfs.tfs");
    let mut bytes = std::fs::read(&source).unwrap();
    bytes[512 + 9] = 0x7f;
    std::fs::write(&source, bytes).unwrap();
    let e = refused(&source, &Convert::default());
    assert!(e.contains("damaged"), "{e}");
    // Not a TFS at all.
    let source = scratch.0.join("zeros");
    std::fs::write(&source, vec![0u8; 1 << 20]).unwrap();
    let e = refused(&source, &Convert::default());
    assert!(e.contains("no TFS file system"), "{e}");
    // A size given that what it holds does not fit.
    let source = scratch.fixture("written-by-the-c-kernel.tfs");
    let small = Convert {
        size: Some(4 << 20),
        ..Convert::default()
    };
    let e = refused(&source, &small);
    assert!(e.ends_with("the image is full"), "{e}");
    // And the source is as it was.
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/written-by-the-c-kernel.tfs");
    let original = std::fs::read(fixture).unwrap();
    assert!(std::fs::read(&source).unwrap()[..original.len()] == original);
}

#[test]
fn what_burrow_does_not_keep_is_said() {
    let scratch = Scratch::new("attributes");
    let image = scratch.0.join("out.img");
    // (children: (a: (user.x: "v")))
    let source = scratch.volume(b"\x91\x88\x08children\x91\x81a\x91\x86user.x\xc1v");
    let e = convert(&source, &image, &Convert::default()).unwrap_err();
    assert!(e.contains("/a: has extended attributes"), "{e}");
    assert!(!image.exists());
    let drop = Convert {
        drop_attributes: true,
        ..Convert::default()
    };
    let done = convert(&source, &image, &drop).unwrap();
    assert_eq!(
        (done.files, &done.attributes[..]),
        (1, &["/a".to_string()][..])
    );
    assert_eq!(read(&image, "/a"), b"");
}

#[test]
fn a_tree_that_is_not_one_is_refused() {
    let scratch = Scratch::new("shape");
    let image = scratch.0.join("out.img");
    // (children: (d: (children: ()) e: the same directory))
    let source = scratch.volume(b"\x91\x88\x08children\x92\x81d\x91\x02\x90\x81e\x10\x05");
    let e = convert(&source, &image, &Convert::default()).unwrap_err();
    assert!(e.contains("a directory with two places"), "{e}");
    // A name no path can say.
    let source = scratch.volume(b"\x91\x88\x08children\x91\x83a/b\x90");
    let e = convert(&source, &image, &Convert::default()).unwrap_err();
    assert!(e.contains("a name no path can say"), "{e}");
    assert!(!image.exists());
}

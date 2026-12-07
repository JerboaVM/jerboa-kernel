//! Images built from a directory, read back through the same code the
//! kernel mounts them with.

use std::path::{Path, PathBuf};

use burrow::{Build, ROOT, build, cat, list, open, resolve};
#[cfg(unix)]
use burrow::{dump, follow, manifest_of};
#[cfg(unix)]
use jk_core::manifest::{MAX_RECORDS, Manifest};

/// A directory of the test's own, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("burrow-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 8) as u8)
        .collect()
}

/// A tree with one of everything an image holds.
fn tree(root: &Path) {
    std::fs::create_dir_all(root.join("etc/app")).unwrap();
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::write(root.join("hello.txt"), b"hello\n").unwrap();
    std::fs::write(root.join("etc/app/config"), pattern(5000, 1)).unwrap();
    std::fs::write(root.join("etc/zero"), b"").unwrap();
    std::fs::write(root.join("big"), pattern(3 << 20 | 123, 2)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::os::unix::fs::symlink("etc/app/config", root.join("link")).unwrap();
        std::fs::hard_link(root.join("hello.txt"), root.join("etc/hello-again")).unwrap();
        // Every mode is set, so that what the tests expect does not
        // depend on the umask of whoever runs them (0002 on some hosts).
        let modes = [
            ("", 0o755),
            ("etc", 0o755),
            ("etc/app", 0o755),
            ("empty", 0o755),
            ("etc/app/config", 0o644),
            ("etc/zero", 0o644),
            ("big", 0o644),
            ("hello.txt", 0o640),
        ];
        for (path, mode) in modes {
            std::fs::set_permissions(root.join(path), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
    }
}

fn fixed() -> Build {
    Build {
        label: "test".into(),
        uuid: Some([7; 16]),
        time: Some(1_700_000_000),
        ..Build::default()
    }
}

fn contents(image: &Path, path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    cat(&mut open(image).unwrap(), path, &mut out).unwrap();
    out
}

#[test]
fn an_image_holds_the_tree_it_was_built_from() {
    let scratch = Scratch::new("tree");
    let (root, image) = (scratch.path("root"), scratch.path("image"));
    tree(&root);
    let built = build(
        &image,
        &Build {
            from: Some(root.clone()),
            ..fixed()
        },
    )
    .unwrap();
    assert_eq!((built.directories, built.skipped), (3, 0));
    assert_eq!(built.size, std::fs::metadata(&image).unwrap().len());

    let report = open(&image).unwrap().check().unwrap();
    assert_eq!(report.directories, 4, "three directories and the root");
    assert_eq!(contents(&image, "/hello.txt"), b"hello\n");
    assert_eq!(contents(&image, "etc/app/config"), pattern(5000, 1));
    assert_eq!(contents(&image, "/etc/zero"), b"");
    assert_eq!(contents(&image, "/big"), pattern(3 << 20 | 123, 2));

    let mut fs = open(&image).unwrap();
    let big = resolve(&mut fs, "/big").unwrap();
    assert_eq!(
        fs.extents(big).unwrap().len(),
        1,
        "a file written in order is one extent"
    );
    let mut listing = Vec::new();
    list(&mut fs, "/etc", &mut listing).unwrap();
    let listing = String::from_utf8(listing).unwrap();
    assert!(
        listing
            .lines()
            .any(|l| l.starts_with("d0755 ") && l.ends_with(" app")),
        "{listing}"
    );
    assert!(listing.contains(" zero"), "{listing}");
    assert!(resolve(&mut fs, "/missing").is_err());

    #[cfg(unix)]
    {
        let link = resolve(&mut fs, "/link").unwrap();
        assert_eq!(fs.readlink(link).unwrap(), b"etc/app/config");
        let hello = resolve(&mut fs, "/hello.txt").unwrap();
        assert_eq!(
            resolve(&mut fs, "/etc/hello-again").unwrap(),
            hello,
            "a hard link stays one file"
        );
        let inode = fs.getattr(hello).unwrap();
        assert_eq!((inode.nlink, inode.mode & 0o7777, inode.uid), (2, 0o640, 0));
        assert_eq!(inode.mtime, 1_700_000_000_000_000_000);
        assert_eq!(report.files, 4);
    }
    assert_eq!(
        fs.getattr(ROOT).unwrap().nlink,
        4,
        "its name, its own `.` and two `..`"
    );
}

#[test]
fn the_same_inputs_give_the_same_bytes() {
    let scratch = Scratch::new("same");
    let root = scratch.path("root");
    tree(&root);
    let build_one = |name: &str| {
        let image = scratch.path(name);
        build(
            &image,
            &Build {
                from: Some(root.clone()),
                ..fixed()
            },
        )
        .unwrap();
        std::fs::read(image).unwrap()
    };
    assert!(
        build_one("a") == build_one("b"),
        "two builds of one tree differ"
    );
}

#[test]
fn an_image_that_is_too_small_is_refused_and_removed() {
    let scratch = Scratch::new("small");
    let (root, image) = (scratch.path("root"), scratch.path("image"));
    tree(&root);
    std::fs::write(root.join("huge"), pattern(6 << 20, 3)).unwrap();
    let e = build(
        &image,
        &Build {
            from: Some(root.clone()),
            size: Some(4 << 20),
            ..fixed()
        },
    )
    .unwrap_err();
    assert!(e.contains("huge") && e.contains("the image is full"), "{e}");
    assert!(!image.exists(), "half an image was left behind");
    for size in [0, 4095, (4 << 20) + 1, 1 << 20] {
        assert!(
            build(
                &image,
                &Build {
                    size: Some(size),
                    ..fixed()
                }
            )
            .is_err(),
            "size {size}"
        );
    }
    assert!(
        build(&image, &fixed()).is_err(),
        "neither a size nor contents"
    );
}

#[test]
fn an_empty_image_of_a_given_size_is_consistent() {
    let scratch = Scratch::new("empty");
    let image = scratch.path("image");
    let built = build(
        &image,
        &Build {
            size: Some(64 << 20),
            ..fixed()
        },
    )
    .unwrap();
    assert_eq!((built.size, built.files), (64 << 20, 0));
    let mut fs = open(&image).unwrap();
    assert_eq!(fs.superblock().blocks, (64 << 20) / 4096);
    assert_eq!(&fs.superblock().label[..5], b"test\0");
    fs.check().unwrap();
}

#[test]
fn damage_is_found_and_never_trusted() {
    let scratch = Scratch::new("damage");
    let (root, image) = (scratch.path("root"), scratch.path("image"));
    tree(&root);
    build(
        &image,
        &Build {
            from: Some(root),
            ..fixed()
        },
    )
    .unwrap();
    let good = std::fs::read(&image).unwrap();

    // Not a file system at all.
    std::fs::write(&image, vec![0u8; 8 << 20]).unwrap();
    assert!(open(&image).is_err_and(|e| e.contains("not a Burrow file system")));

    // A flipped bit in any metadata block is an error from `open`, from
    // `check` or from the read that meets it: never a panic, and never
    // different contents taken for good.
    let blocks = good.len() / 4096;
    let mut flips = 0;
    for block in (0..blocks).step_by(blocks.div_ceil(400).max(1)) {
        if good[block * 4096..(block + 1) * 4096]
            .iter()
            .all(|b| *b == 0)
        {
            continue;
        }
        let mut bad = good.clone();
        bad[block * 4096 + 9] ^= 0x40;
        std::fs::write(&image, &bad).unwrap();
        flips += 1;
        let Ok(mut fs) = open(&image) else { continue };
        if fs.check().is_err() {
            continue;
        }
        // The check passed: the flip was in file data or in space nothing
        // uses, so every piece of metadata still reads the same.
        let mut names = Vec::new();
        list(&mut fs, "/", &mut names).unwrap();
        let mut expected = Vec::new();
        std::fs::write(&image, &good).unwrap();
        list(&mut open(&image).unwrap(), "/", &mut expected).unwrap();
        assert_eq!(names, expected, "block {block}");
    }
    assert!(flips > 20, "the sweep flipped only {flips} blocks");
}

#[cfg(unix)]
fn runs(program: &str) -> Manifest {
    Manifest {
        program: Some(program.into()),
        args: vec!["--verbose".into(), "two words".into()],
        env: vec!["HOME=/root".into()],
        cwd: Some("/etc/app".into()),
        user: Some((999, 998)),
        fork: Some(16),
    }
}

/// The tree, with a program in it and a link to the program.
#[cfg(unix)]
fn tree_that_runs(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    tree(root);
    std::fs::create_dir_all(root.join("usr/bin")).unwrap();
    std::fs::write(root.join("usr/bin/server"), pattern(9000, 5)).unwrap();
    std::fs::set_permissions(
        root.join("usr/bin/server"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    // As distributions have it: /bin is /usr/bin.
    std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();
    std::os::unix::fs::symlink("/bin/../bin/server", root.join("start")).unwrap();
}

#[test]
#[cfg(unix)]
fn an_image_says_what_it_runs() {
    let scratch = Scratch::new("manifest");
    let root = scratch.path("root");
    tree_that_runs(&root);
    let image = scratch.path("image");
    // No manifest unless asked: a volume runs nothing.
    build(
        &image,
        &Build {
            from: Some(root.clone()),
            ..fixed()
        },
    )
    .unwrap();
    assert_eq!(manifest_of(&image).unwrap(), None);
    let plain = std::fs::read(&image).unwrap();

    // The program by its name, and through links as the kernel will
    // follow them.
    for program in ["/usr/bin/server", "/bin/server", "/start"] {
        build(
            &image,
            &Build {
                from: Some(root.clone()),
                manifest: Some(runs(program)),
                ..fixed()
            },
        )
        .unwrap();
        assert_eq!(manifest_of(&image).unwrap(), Some(runs(program)));
        let mut fs = open(&image).unwrap();
        fs.check().unwrap();
        assert_eq!(
            follow(&mut fs, program).unwrap(),
            resolve(&mut fs, "/usr/bin/server").unwrap()
        );
    }
    // The manifest is beside the file system, not in it: the same files
    // are the same blocks, with it or without.
    let with = std::fs::read(&image).unwrap();
    assert_eq!(with.len(), plain.len());
    let differ: Vec<usize> = (0..with.len() / 512)
        .filter(|s| with[s * 512..(s + 1) * 512] != plain[s * 512..(s + 1) * 512])
        .collect();
    assert!(
        !differ.is_empty()
            && differ
                .iter()
                .all(|s| (1..8).contains(s) || (9..16).contains(s)),
        "sectors that differ: {differ:?}"
    );
    let mut listing = Vec::new();
    list(&mut open(&image).unwrap(), "/", &mut listing).unwrap();
    assert!(!String::from_utf8(listing).unwrap().contains("manifest"));
}

#[test]
#[cfg(unix)]
fn an_image_that_could_not_start_is_not_made() {
    let scratch = Scratch::new("unrunnable");
    let root = scratch.path("root");
    tree_that_runs(&root);
    std::os::unix::fs::symlink("round", root.join("round")).unwrap();
    let image = scratch.path("image");
    let refused = |m: Manifest| {
        let e = build(
            &image,
            &Build {
                from: Some(root.clone()),
                manifest: Some(m),
                ..fixed()
            },
        )
        .unwrap_err();
        assert!(!image.exists(), "an image was left: {e}");
        e
    };
    assert!(refused(runs("/usr/bin/missing")).contains("not in the image"));
    assert!(refused(runs("/usr/bin")).contains("not a file"));
    // 0640: a file nobody may execute.
    assert!(refused(runs("/hello.txt")).contains("may not be executed"));
    assert!(refused(runs("/round")).contains("too many symbolic links"));
    let mut m = runs("/usr/bin/server");
    m.cwd = Some("/hello.txt".into());
    assert!(refused(m).contains("not one"));
    let mut m = runs("/usr/bin/server");
    m.args.push("x".repeat(MAX_RECORDS));
    assert!(refused(m).contains("TooLong"));
}

/// Every file under `root`, with what tells two trees apart.
#[cfg(unix)]
fn survey(root: &Path) -> Vec<(String, String)> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            let what = if meta.is_symlink() {
                format!("link to {}", std::fs::read_link(&path).unwrap().display())
            } else if meta.is_dir() {
                pending.push(path.clone());
                format!("directory {:o}", meta.mode() & 0o7777)
            } else {
                let bytes = std::fs::read(&path).unwrap();
                let sum = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                    (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
                });
                format!(
                    "file {:o} of {} bytes, {sum:x}, {} names",
                    meta.mode() & 0o7777,
                    bytes.len(),
                    meta.nlink()
                )
            };
            out.push((name, what));
        }
    }
    out.sort();
    out
}

#[test]
#[cfg(unix)]
fn a_dump_is_the_tree_the_image_was_built_from() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let scratch = Scratch::new("dump");
    let root = scratch.path("root");
    tree_that_runs(&root);
    // A file that is mostly a hole, and a directory nobody may write to
    // with a file in it.
    let sparse = std::fs::File::create(root.join("sparse")).unwrap();
    sparse.set_len(40 << 20).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&sparse, b"end", (40 << 20) - 3).unwrap();
    std::fs::create_dir(root.join("sealed")).unwrap();
    std::fs::write(root.join("sealed/inside"), b"kept").unwrap();
    std::fs::set_permissions(root.join("sealed"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let image = scratch.path("image");
    build(
        &image,
        &Build {
            from: Some(root.clone()),
            ..fixed()
        },
    )
    .unwrap();
    let out = scratch.path("out");
    let done = dump(&mut open(&image).unwrap(), &out).unwrap();
    assert_eq!(survey(&out), survey(&root));
    assert_eq!((done.symlinks, done.links), (3, 1));
    // The names of one file are one file again.
    assert_eq!(
        std::fs::metadata(out.join("hello.txt")).unwrap().ino(),
        std::fs::metadata(out.join("etc/hello-again"))
            .unwrap()
            .ino()
    );
    // The hole did not become forty megabytes of zeros on the host.
    assert!(std::fs::metadata(out.join("sparse")).unwrap().blocks() * 512 < 4 << 20);
    // Times are the image's.
    assert_eq!(
        std::fs::metadata(out.join("big")).unwrap().mtime(),
        1_700_000_000
    );

    // Nothing is written into a directory that has something.
    let e = dump(&mut open(&image).unwrap(), &out).unwrap_err();
    assert!(e.contains("not empty"), "{e}");
    for dir in [root.join("sealed"), out.join("sealed")] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// An image is not trusted: a name in it that is a path would be written
/// somewhere else.
#[test]
#[cfg(unix)]
fn a_dump_writes_nothing_outside_its_directory() {
    use jk_core::burrow::format::S_IFREG;
    let scratch = Scratch::new("escape");
    let image = scratch.path("image");
    build(
        &image,
        &Build {
            size: Some(8 << 20),
            ..fixed()
        },
    )
    .unwrap();
    for name in ["../escaped", "a/b", "..", "."] {
        let disk = std::sync::Arc::new(burrow::FileDisk::open(&image, false).unwrap());
        let mut fs = jk_core::burrow::Fs::mount(disk).unwrap();
        // The file system itself refuses such a name; if it ever did not,
        // the dump still must.
        match fs.create(ROOT, name.as_bytes(), S_IFREG | 0o644, 0, 0, 0, 0) {
            Err(_) => continue,
            Ok(_) => fs.unmount().unwrap(),
        }
        let out = scratch.path("out");
        let _ = std::fs::remove_dir_all(&out);
        let e = dump(&mut open(&image).unwrap(), &out).unwrap_err();
        assert!(e.contains("cannot be written here"), "{name}: {e}");
        assert!(!scratch.path("escaped").exists());
    }
}

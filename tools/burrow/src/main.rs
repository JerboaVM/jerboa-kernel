//! `burrow`: build, check and read Burrow images.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use burrow::{Build, build, cat, list, open};

const USAGE: &str = "\
burrow <command> ...

  mkfs IMAGE [options]     make an image
      --size SIZE          bytes, or with K, M, G; default: what --from needs
      --from DIR           fill the image with the contents of DIR
      --label TEXT         up to 32 bytes
      --uuid HEX           32 hex digits; default: random
      --time SECONDS       every time stamp, in seconds since 1970; default:
                           each file's own, or $SOURCE_DATE_EPOCH if it is set
      --owner UID:GID      owner of every file; default 0:0
  check IMAGE              verify every structure of an image; exit 1 if broken
  info IMAGE               label, size and usage
  ls IMAGE [PATH]          list a directory
  cat IMAGE PATH           print a file
  convert TFS IMAGE [options]
                           copy a TFS image or volume of the C kernel into
                           a new Burrow image, and verify the copy; the
                           source is only read
      --size SIZE          default: the size of the source, or what fits
      --boot               the boot partition of an image, not its root
      --drop-attributes    leave extended attributes behind (Burrow has none)
  tfs info|ls TFS [--boot] what a TFS image or volume holds

With --uuid and --time the image is a function of its inputs: the same tree
gives the same bytes.";

fn size(text: &str) -> Result<u64, String> {
    let (digits, shift) = match text.as_bytes().last() {
        Some(b'K' | b'k') => (&text[..text.len() - 1], 10),
        Some(b'M' | b'm') => (&text[..text.len() - 1], 20),
        Some(b'G' | b'g') => (&text[..text.len() - 1], 30),
        _ => (text, 0),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .ok_or_else(|| format!("{text:?} is not a size"))
}

fn uuid(text: &str) -> Result<[u8; 16], String> {
    let hex: Vec<u8> = text.bytes().filter(|b| *b != b'-').collect();
    let mut out = [0u8; 16];
    if hex.len() != 32 {
        return Err(format!("{text:?} is not a UUID"));
    }
    for (i, pair) in hex.chunks(2).enumerate() {
        out[i] = std::str::from_utf8(pair)
            .ok()
            .and_then(|p| u8::from_str_radix(p, 16).ok())
            .ok_or_else(|| format!("{text:?} is not a UUID"))?;
    }
    Ok(out)
}

fn mkfs(args: &[String]) -> Result<(), String> {
    let mut image = None;
    let mut b = Build {
        time: std::env::var("SOURCE_DATE_EPOCH")
            .ok()
            .and_then(|s| s.parse().ok()),
        ..Build::default()
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--size" => b.size = Some(size(value()?)?),
            "--from" => b.from = Some(PathBuf::from(value()?)),
            "--label" => b.label = value()?.clone(),
            "--uuid" => b.uuid = Some(uuid(value()?)?),
            "--time" => b.time = Some(value()?.parse().map_err(|e| format!("--time: {e}"))?),
            "--owner" => {
                let v = value()?;
                let ids = v
                    .split_once(':')
                    .and_then(|(u, g)| Some((u.parse().ok()?, g.parse().ok()?)));
                (b.uid, b.gid) = ids.ok_or_else(|| format!("--owner: {v:?} is not UID:GID"))?;
            }
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ if image.is_none() => image = Some(PathBuf::from(a)),
            _ => return Err(format!("unexpected argument {a:?}")),
        }
    }
    let image = image.ok_or("mkfs needs the image's path")?;
    let built = build(&image, &b)?;
    println!(
        "{}: {} MiB, {} files, {} directories, {} symlinks, {} bytes of data",
        image.display(),
        built.size >> 20,
        built.files,
        built.directories,
        built.symlinks,
        built.bytes
    );
    if built.skipped > 0 {
        eprintln!(
            "burrow: {} entries left out: neither files, directories nor symlinks",
            built.skipped
        );
    }
    Ok(())
}

fn run(args: &[String]) -> Result<(), String> {
    let image = |at: usize| args.get(at).map(Path::new).ok_or_else(|| USAGE.to_string());
    let stdout = &mut std::io::stdout().lock();
    match args.first().map(String::as_str) {
        Some("mkfs") => mkfs(&args[1..]),
        Some("check") => {
            let report = open(image(1)?)?
                .check()
                .map_err(|e| format!("{}: {e:?}", args[1]))?;
            println!(
                "ok: {} files, {} directories, {} others; {} data blocks, {} metadata blocks, {} free",
                report.files,
                report.directories,
                report.others,
                report.data_blocks,
                report.meta_blocks,
                report.free_blocks
            );
            Ok(())
        }
        Some("info") => {
            let fs = open(image(1)?)?;
            let (sb, stats) = (fs.superblock(), fs.stats());
            let label = sb.label.split(|b| *b == 0).next().unwrap_or_default();
            let hex: String = sb.uuid.iter().map(|b| format!("{b:02x}")).collect();
            println!("label:   {}", String::from_utf8_lossy(label));
            println!("uuid:    {hex}");
            println!("size:    {} blocks of 4096 bytes", sb.blocks);
            println!("free:    {} blocks", stats.free_blocks);
            println!("inodes:  {} in use", stats.inodes - stats.free_inodes);
            println!("journal: {} blocks", sb.journal_blocks);
            Ok(())
        }
        Some("ls") => list(
            &mut open(image(1)?)?,
            args.get(2).map_or("/", String::as_str),
            stdout,
        ),
        Some("cat") => cat(&mut open(image(1)?)?, args.get(2).ok_or(USAGE)?, stdout),
        Some("convert") => {
            let mut how = burrow::tfs::Convert::default();
            let mut paths = Vec::new();
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--size" => {
                        how.size = Some(size(it.next().ok_or("--size needs a value")?)?);
                    }
                    "--boot" => how.which = burrow::tfs::Which::Boot,
                    "--drop-attributes" => how.drop_attributes = true,
                    s if s.starts_with("--") => return Err(format!("unknown option {s}")),
                    _ => paths.push(Path::new(a)),
                }
            }
            let [source, image] = paths[..] else {
                return Err(USAGE.into());
            };
            let done = burrow::tfs::convert(source, image, &how)?;
            println!(
                "{}: {} MiB, {} files, {} directories, {} symlinks, {} more names of files, {} bytes of data; verified against {}",
                image.display(),
                done.size >> 20,
                done.files,
                done.directories,
                done.symlinks,
                done.links,
                done.bytes,
                source.display()
            );
            for path in &done.sockets {
                eprintln!("burrow: left out, the name of a socket: {path}");
            }
            for path in &done.attributes {
                eprintln!("burrow: left out, the extended attributes of {path}");
            }
            Ok(())
        }
        Some("tfs") => {
            let which = if args.iter().any(|a| a == "--boot") {
                burrow::tfs::Which::Boot
            } else {
                burrow::tfs::Which::Root
            };
            let source = args
                .iter()
                .skip(2)
                .find(|a| !a.starts_with("--"))
                .map(Path::new)
                .ok_or(USAGE)?;
            match args.get(1).map(String::as_str) {
                Some("info") => burrow::tfs::info(source, which, stdout),
                Some("ls") => burrow::tfs::list(source, which, stdout),
                _ => Err(USAGE.into()),
            }
        }
        Some("help" | "--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("burrow: {e}");
            ExitCode::FAILURE
        }
    }
}

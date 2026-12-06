//! `burrow`: build, check and read Burrow images.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use burrow::{Build, build, cat, list, open};
use jk_core::manifest::Manifest;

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
      --program PATH       what the image runs: a file in it. With this the
                           image has a manifest, and these say the rest:
      --arg TEXT           an argument of the program; repeat for more
      --env KEY=VALUE      a variable of its environment; repeat for more
      --cwd DIR            the directory it starts in; default /
      --user UID:GID       who it runs as; default 0:0
      --fork N             it may make copies of itself with fork, up to N
                           processes at once; default: it may not
  check IMAGE              verify every structure of an image; exit 1 if broken
  info IMAGE               label, size and usage
  ls IMAGE [PATH]          list a directory
  cat IMAGE PATH           print a file
  manifest IMAGE [--json]  what the image runs and how
  dump IMAGE DIR           write everything the image holds under DIR,
                           which must be empty or not exist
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
    let mut m = Manifest::default();
    let mut said = false;
    let pair = |opt: &str, v: &str| -> Result<(u32, u32), String> {
        v.split_once(':')
            .and_then(|(u, g)| Some((u.parse().ok()?, g.parse().ok()?)))
            .ok_or_else(|| format!("{opt}: {v:?} is not UID:GID"))
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--program" => m.program = Some(value()?.clone()),
            "--arg" => m.args.push(value()?.clone()),
            "--env" => m.env.push(value()?.clone()),
            "--cwd" => m.cwd = Some(value()?.clone()),
            "--user" => m.user = Some(pair("--user", value()?)?),
            "--fork" => {
                m.fork = Some(value()?.parse().map_err(|e| format!("--fork: {e}"))?);
            }
            "--size" => b.size = Some(size(value()?)?),
            "--from" => b.from = Some(PathBuf::from(value()?)),
            "--label" => b.label = value()?.clone(),
            "--uuid" => b.uuid = Some(uuid(value()?)?),
            "--time" => b.time = Some(value()?.parse().map_err(|e| format!("--time: {e}"))?),
            "--owner" => (b.uid, b.gid) = pair("--owner", value()?)?,
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ if image.is_none() => image = Some(PathBuf::from(a)),
            _ => return Err(format!("unexpected argument {a:?}")),
        }
    }
    let image = image.ok_or("mkfs needs the image's path")?;
    said |= m != Manifest::default();
    if said {
        if m.program.is_none() {
            return Err(
                "--arg, --env, --cwd, --user and --fork say how --program runs: name it".into(),
            );
        }
        // The same refusals as when it is read, before anything is made.
        m.encode()
            .map_err(|e| format!("the manifest: {}", why(e)))?;
        b.manifest = Some(m);
    }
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

/// A manifest that cannot be, in words for whoever wrote the options.
fn why(e: jk_core::manifest::Error) -> String {
    use jk_core::manifest::Error;
    match e {
        Error::TooLong => format!(
            "the program, its arguments and its environment take more than the {} bytes an image has for them; give the rest when the image is run",
            jk_core::manifest::MAX_RECORDS
        ),
        Error::Record(1) => "the program must be a path from /, with no zero byte".into(),
        Error::Record(2) => "an argument has a zero byte or is not text".into(),
        Error::Record(3) => "a variable must be KEY=VALUE, with no zero byte".into(),
        Error::Record(4) => "the directory must be a path from /".into(),
        e => format!("{e:?}"),
    }
}

/// A string as JSON writes one.
fn json(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn show_manifest(image: &Path, as_json: bool) -> Result<(), String> {
    let m = burrow::manifest_of(image)?;
    if as_json {
        // One object, the same fields always: for programs.
        let m = m.unwrap_or_default();
        let list = |items: &[String]| items.iter().map(|s| json(s)).collect::<Vec<_>>().join(",");
        println!(
            "{{\"program\":{},\"args\":[{}],\"env\":[{}],\"cwd\":{},\"user\":{},\"fork\":{}}}",
            m.program.as_deref().map_or("null".into(), json),
            list(&m.args),
            list(&m.env),
            m.cwd.as_deref().map_or("null".into(), json),
            m.user.map_or("null".into(), |(u, g)| format!(
                "{{\"uid\":{u},\"gid\":{g}}}"
            )),
            m.fork.map_or("null".into(), |n| n.to_string()),
        );
        return Ok(());
    }
    let Some(m) = m else {
        println!("no manifest: the image runs nothing by itself");
        return Ok(());
    };
    println!("program: {}", m.program.as_deref().unwrap_or("(none)"));
    for arg in &m.args {
        println!("arg:     {arg:?}");
    }
    for pair in &m.env {
        println!("env:     {pair}");
    }
    println!("cwd:     {}", m.cwd.as_deref().unwrap_or("/"));
    let (uid, gid) = m.user.unwrap_or((0, 0));
    println!("user:    {uid}:{gid}");
    match m.fork {
        Some(n) if n > 1 => println!("fork:    up to {n} processes"),
        _ => println!("fork:    no"),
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
        Some("manifest") => show_manifest(image(1)?, args.iter().any(|a| a == "--json")),
        Some("dump") => {
            let to = Path::new(args.get(2).ok_or(USAGE)?);
            let done = burrow::dump(&mut open(image(1)?)?, to)?;
            println!(
                "{}: {} files, {} directories, {} symlinks, {} more names of files, {} bytes of data",
                to.display(),
                done.files,
                done.directories,
                done.symlinks,
                done.links,
                done.bytes
            );
            Ok(())
        }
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
            match &done.program {
                Some(program) => println!("it runs {program}: see `burrow manifest`"),
                None => println!("it runs nothing: a volume"),
            }
            for name in &done.settings {
                eprintln!("burrow: left out, a setting of the C kernel: {name}");
            }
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

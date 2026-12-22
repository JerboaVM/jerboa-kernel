//! POSIX tar (USTAR + PAX) export and import for Burrow images.
//!
//! Exporting to tar and building from tar never touch the host file system's
//! permissions, ownership, link support or case sensitivity, so the same
//! archive round-trips identically on Linux, macOS and Windows.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use jk_core::burrow::format::{BLOCK, NAME_MAX, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use jk_core::burrow::{Fs, SetAttr};

use crate::{Built, Dumped, ROOT, SIZE_MIN, fs_error, resolve};

const TAR_BLOCK: usize = 512;
const MAX_USTAR_OCTAL_7: u64 = 0o7_777_777;
const MAX_USTAR_OCTAL_11: u64 = 0o77_777_777_777;
const MAX_PAX_BLOCK: u64 = 1 << 20;

/// Writes everything `fs` holds as a deterministic POSIX PAX/USTAR tar archive
/// to `out`. Works on every host OS and preserves contents, modes, owners,
/// timestamps, directories, symbolic links, hard links and case-sensitive names.
pub fn export(fs: &mut Fs, out: &mut dyn Write) -> Result<Dumped, String> {
    let mut w = BufWriter::new(out);
    let mut done = Dumped::default();
    let mut first: HashMap<u32, String> = HashMap::new();
    let mut buf = vec![0u8; 1 << 20];

    let root_inode = fs.getattr(ROOT).map_err(|e| fs_error("/", e))?;
    if (root_inode.mode & 0o7777) != 0o755 || root_inode.uid != 0 || root_inode.gid != 0 {
        write_entry_header(
            &mut w,
            &HeaderOut {
                path: "./",
                typeflag: b'5',
                mode: u32::from(root_inode.mode & 0o7777),
                uid: u64::from(root_inode.uid),
                gid: u64::from(root_inode.gid),
                size: 0,
                mtime: root_inode.mtime / 1_000_000_000,
                linkname: "",
            },
        )?;
    }

    export_dir(fs, ROOT, "", &mut first, &mut buf, &mut done, &mut w)?;

    // End of archive: two 512-byte zero blocks.
    w.write_all(&[0u8; TAR_BLOCK * 2])
        .map_err(|e| format!("writing tar end: {e}"))?;
    w.flush().map_err(|e| format!("flushing tar: {e}"))?;
    Ok(done)
}

fn export_dir(
    fs: &mut Fs,
    dir: u32,
    prefix: &str,
    first: &mut HashMap<u32, String>,
    buf: &mut [u8],
    done: &mut Dumped,
    w: &mut dyn Write,
) -> Result<(), String> {
    let mut entries = Vec::new();
    let mut cookie = 0;
    loop {
        let batch = fs
            .readdir(dir, cookie, 256)
            .map_err(|e| fs_error(if prefix.is_empty() { "/" } else { prefix }, e))?;
        let Some(last) = batch.last() else {
            break;
        };
        cookie = last.next;
        entries.extend(batch);
    }
    // Deterministic archive order regardless of directory block layout.
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    for entry in entries {
        let name = std::str::from_utf8(&entry.name)
            .ok()
            .filter(|n| !n.is_empty() && *n != "." && *n != ".." && !n.contains(['/', '\0']));
        let Some(name) = name else {
            return Err(format!(
                "/{prefix}: entry name cannot be archived: {:?}",
                String::from_utf8_lossy(&entry.name)
            ));
        };
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let inode = fs.getattr(entry.ino).map_err(|e| fs_error(&path, e))?;
        let mode = u32::from(inode.mode & 0o7777);
        let uid = u64::from(inode.uid);
        let gid = u64::from(inode.gid);
        let mtime = inode.mtime / 1_000_000_000;

        match inode.mode & S_IFMT {
            S_IFDIR => {
                let dir_path = format!("{path}/");
                write_entry_header(
                    w,
                    &HeaderOut {
                        path: &dir_path,
                        typeflag: b'5',
                        mode,
                        uid,
                        gid,
                        size: 0,
                        mtime,
                        linkname: "",
                    },
                )?;
                done.directories += 1;
                export_dir(fs, entry.ino, &path, first, buf, done, w)?;
            }
            S_IFLNK => {
                let target = fs.readlink(entry.ino).map_err(|e| fs_error(&path, e))?;
                let target = String::from_utf8(target)
                    .map_err(|_| format!("{path}: symlink target is not UTF-8"))?;
                write_entry_header(
                    w,
                    &HeaderOut {
                        path: &path,
                        typeflag: b'2',
                        mode,
                        uid,
                        gid,
                        size: 0,
                        mtime,
                        linkname: &target,
                    },
                )?;
                done.symlinks += 1;
            }
            S_IFREG => {
                if let Some(other) = first.get(&entry.ino) {
                    write_entry_header(
                        w,
                        &HeaderOut {
                            path: &path,
                            typeflag: b'1',
                            mode,
                            uid,
                            gid,
                            size: 0,
                            mtime,
                            linkname: other,
                        },
                    )?;
                    done.links += 1;
                    continue;
                }
                write_entry_header(
                    w,
                    &HeaderOut {
                        path: &path,
                        typeflag: b'0',
                        mode,
                        uid,
                        gid,
                        size: inode.size,
                        mtime,
                        linkname: "",
                    },
                )?;
                let mut offset = 0u64;
                while offset < inode.size {
                    let want = ((inode.size - offset) as usize).min(buf.len());
                    let n = fs
                        .read(entry.ino, offset, &mut buf[..want])
                        .map_err(|e| fs_error(&path, e))?;
                    if n == 0 {
                        return Err(format!("{path}: unexpected end of file at offset {offset}"));
                    }
                    w.write_all(&buf[..n])
                        .map_err(|e| format!("writing {path} to tar: {e}"))?;
                    offset += n as u64;
                }
                let rem = (inode.size as usize) % TAR_BLOCK;
                if rem != 0 {
                    let pad = [0u8; TAR_BLOCK];
                    w.write_all(&pad[..TAR_BLOCK - rem])
                        .map_err(|e| format!("padding {path} in tar: {e}"))?;
                }
                done.files += 1;
                done.bytes += inode.size;
                if inode.nlink > 1 {
                    first.insert(entry.ino, path);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

struct HeaderOut<'a> {
    path: &'a str,
    typeflag: u8,
    mode: u32,
    uid: u64,
    gid: u64,
    size: u64,
    mtime: u64,
    linkname: &'a str,
}

fn write_entry_header(w: &mut dyn Write, h: &HeaderOut<'_>) -> Result<(), String> {
    let mut pax = Vec::new();
    let need_pax_path = h.path.len() > 100 || !h.path.is_ascii();
    let need_pax_link = h.linkname.len() > 100 || !h.linkname.is_ascii();
    if need_pax_path {
        push_pax(&mut pax, "path", h.path);
    }
    if need_pax_link {
        push_pax(&mut pax, "linkpath", h.linkname);
    }
    if h.size > MAX_USTAR_OCTAL_11 {
        push_pax(&mut pax, "size", &h.size.to_string());
    }
    if h.uid > MAX_USTAR_OCTAL_7 {
        push_pax(&mut pax, "uid", &h.uid.to_string());
    }
    if h.gid > MAX_USTAR_OCTAL_7 {
        push_pax(&mut pax, "gid", &h.gid.to_string());
    }
    if h.mtime > MAX_USTAR_OCTAL_11 {
        push_pax(&mut pax, "mtime", &h.mtime.to_string());
    }

    if !pax.is_empty() {
        let pax_name = fallback_ascii("pax", h.path, 90);
        write_raw_ustar(
            w,
            &HeaderOut {
                path: &pax_name,
                typeflag: b'x',
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: pax.len() as u64,
                mtime: 0,
                linkname: "",
            },
        )?;
        w.write_all(&pax)
            .map_err(|e| format!("writing PAX header: {e}"))?;
        let rem = pax.len() % TAR_BLOCK;
        if rem != 0 {
            let pad = [0u8; TAR_BLOCK];
            w.write_all(&pad[..TAR_BLOCK - rem])
                .map_err(|e| format!("padding PAX header: {e}"))?;
        }
    }

    let ustar_path;
    let path_field = if need_pax_path {
        ustar_path = fallback_ascii("", h.path, 100);
        ustar_path.as_str()
    } else {
        h.path
    };
    let ustar_link;
    let link_field = if need_pax_link {
        ustar_link = fallback_ascii("", h.linkname, 100);
        ustar_link.as_str()
    } else {
        h.linkname
    };
    write_raw_ustar(
        w,
        &HeaderOut {
            path: path_field,
            typeflag: h.typeflag,
            mode: h.mode,
            uid: if h.uid > MAX_USTAR_OCTAL_7 { 0 } else { h.uid },
            gid: if h.gid > MAX_USTAR_OCTAL_7 { 0 } else { h.gid },
            size: if h.size > MAX_USTAR_OCTAL_11 {
                0
            } else {
                h.size
            },
            mtime: if h.mtime > MAX_USTAR_OCTAL_11 {
                0
            } else {
                h.mtime
            },
            linkname: link_field,
        },
    )
}

fn push_pax(out: &mut Vec<u8>, key: &str, value: &str) {
    // Format: "<len> <key>=<value>\n", where <len> includes itself.
    let rest_len = 1 + key.len() + 1 + value.len() + 1;
    let mut digits = 1usize;
    loop {
        let total = digits + rest_len;
        let actual_digits = total.to_string().len();
        if actual_digits == digits {
            let _ = writeln!(out, "{total} {key}={value}");
            break;
        }
        digits = actual_digits;
    }
}

fn fallback_ascii(prefix: &str, s: &str, max: usize) -> String {
    let mut out = String::with_capacity(max);
    for ch in prefix.chars() {
        if out.len() >= max {
            break;
        }
        out.push(ch);
    }
    if !prefix.is_empty() && out.len() < max {
        out.push('/');
    }
    for b in s.bytes() {
        if out.len() >= max {
            break;
        }
        let c = if b.is_ascii_graphic() || b == b' ' {
            b as char
        } else {
            '_'
        };
        out.push(c);
    }
    out
}

fn write_raw_ustar(w: &mut dyn Write, h: &HeaderOut<'_>) -> Result<(), String> {
    let mut block = [0u8; TAR_BLOCK];
    let pb = h.path.as_bytes();
    let plen = pb.len().min(100);
    block[..plen].copy_from_slice(&pb[..plen]);

    write_octal(&mut block[100..108], u64::from(h.mode & 0o7777));
    write_octal(&mut block[108..116], h.uid);
    write_octal(&mut block[116..124], h.gid);
    write_octal(&mut block[124..136], h.size);
    write_octal(&mut block[136..148], h.mtime);
    block[148..156].fill(b' ');
    block[156] = h.typeflag;

    let lb = h.linkname.as_bytes();
    let llen = lb.len().min(100);
    block[157..157 + llen].copy_from_slice(&lb[..llen]);

    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[329..337].copy_from_slice(b"0000000\0");
    block[337..345].copy_from_slice(b"0000000\0");

    let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
    let chk = format!("{sum:06o}\0 ");
    block[148..156].copy_from_slice(chk.as_bytes());

    w.write_all(&block)
        .map_err(|e| format!("writing tar header for {}: {e}", h.path))
}

fn write_octal(dst: &mut [u8], value: u64) {
    let width = dst.len() - 1;
    let s = format!("{value:0width$o}");
    let bytes = s.as_bytes();
    let start = bytes.len().saturating_sub(width);
    dst[..width].copy_from_slice(&bytes[start..]);
    dst[width] = 0;
}

/// Estimates the Burrow image size needed to hold the tar archive at `path`.
pub fn estimate(path: &Path) -> Result<u64, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut r = BufReader::new(file);
    let mut blocks = 0u64;
    let mut entries = 0u64;
    let mut global_pax = HashMap::new();
    while let Some(hdr) = read_next_header(&mut r, &mut global_pax)? {
        entries += 1;
        match hdr.typeflag {
            b'5' => blocks += 1,
            b'0' | 0 => blocks += hdr.size.div_ceil(BLOCK as u64),
            _ => {}
        }
        skip_padded(&mut r, hdr.size)?;
    }
    let bytes = blocks * BLOCK as u64 + entries * 512;
    Ok((bytes + bytes / 10 + SIZE_MIN).next_multiple_of(1 << 20))
}

/// Fills `fs` from the tar archive at `path`.
///
/// When `owner_override` is `Some((uid, gid))`, every entry receives that
/// owner; when `None`, each entry keeps the `uid` and `gid` recorded in the
/// tar archive. When `fixed_time_ns` is `Some(ns)`, every entry receives that
/// timestamp; when `None`, each entry keeps its tar `mtime`.
pub fn fill(
    fs: &mut Fs,
    path: &Path,
    owner_override: Option<(u32, u32)>,
    fixed_time_ns: Option<u64>,
) -> Result<Built, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut r = BufReader::new(file);
    let mut global_pax = HashMap::new();
    let mut built = Built::default();
    let mut buf = vec![0u8; 1 << 20];

    while let Some(hdr) = read_next_header(&mut r, &mut global_pax)? {
        let uid = owner_override.map_or(hdr.uid, |(u, _)| u);
        let gid = owner_override.map_or(hdr.gid, |(_, g)| g);
        let time = fixed_time_ns.unwrap_or_else(|| hdr.mtime.saturating_mul(1_000_000_000));
        let mode = (hdr.mode & 0o7777) as u16;

        let components = clean_components(&hdr.path)?;
        if components.is_empty() {
            if hdr.typeflag == b'5' {
                fs.setattr(
                    ROOT,
                    &SetAttr {
                        mode: Some(mode),
                        uid: Some(uid),
                        gid: Some(gid),
                        atime: Some(time),
                        mtime: Some(time),
                    },
                    time,
                )
                .map_err(|e| fs_error("/", e))?;
            }
            skip_padded(&mut r, hdr.size)?;
            continue;
        }

        let (parent_parts, leaf) = components.split_at(components.len() - 1);
        let leaf = leaf[0];
        let parent = ensure_parents(fs, parent_parts, owner_override, time, &mut built)?;

        match hdr.typeflag {
            b'5' => {
                if let Some((ino, _)) = fs
                    .lookup(parent, leaf.as_bytes())
                    .map_err(|e| fs_error(&hdr.path, e))?
                {
                    let existing = fs.getattr(ino).map_err(|e| fs_error(&hdr.path, e))?;
                    if existing.mode & S_IFMT != S_IFDIR {
                        return Err(format!("{}: file/directory collision", hdr.path));
                    }
                    fs.setattr(
                        ino,
                        &SetAttr {
                            mode: Some(mode),
                            uid: Some(uid),
                            gid: Some(gid),
                            atime: Some(time),
                            mtime: Some(time),
                        },
                        time,
                    )
                    .map_err(|e| fs_error(&hdr.path, e))?;
                } else {
                    fs.create(parent, leaf.as_bytes(), S_IFDIR | mode, uid, gid, 0, time)
                        .map_err(|e| fs_error(&hdr.path, e))?;
                    built.directories += 1;
                }
                skip_padded(&mut r, hdr.size)?;
            }
            b'2' => {
                remove_existing_non_dir(fs, parent, leaf, &hdr.path, time)?;
                fs.symlink(
                    parent,
                    leaf.as_bytes(),
                    hdr.linkname.as_bytes(),
                    uid,
                    gid,
                    time,
                )
                .map_err(|e| fs_error(&hdr.path, e))?;
                built.symlinks += 1;
                skip_padded(&mut r, hdr.size)?;
            }
            b'1' => {
                let target_parts = clean_components(&hdr.linkname)?;
                if target_parts.is_empty() {
                    return Err(format!(
                        "{}: hard link target {:?} is invalid",
                        hdr.path, hdr.linkname
                    ));
                }
                let target_path = target_parts.join("/");
                let target_ino = resolve(fs, &target_path)?;
                let target_meta = fs
                    .getattr(target_ino)
                    .map_err(|e| fs_error(&hdr.linkname, e))?;
                if target_meta.mode & S_IFMT == S_IFDIR {
                    return Err(format!(
                        "{}: hard link target {} is a directory",
                        hdr.path, hdr.linkname
                    ));
                }
                remove_existing_non_dir(fs, parent, leaf, &hdr.path, time)?;
                fs.link(target_ino, parent, leaf.as_bytes(), time)
                    .map_err(|e| fs_error(&hdr.path, e))?;
                skip_padded(&mut r, hdr.size)?;
            }
            b'0' | 0 => {
                remove_existing_non_dir(fs, parent, leaf, &hdr.path, time)?;
                let ino = fs
                    .create(parent, leaf.as_bytes(), S_IFREG | mode, uid, gid, 0, time)
                    .map_err(|e| fs_error(&hdr.path, e))?;
                let mut offset = 0u64;
                while offset < hdr.size {
                    let want = ((hdr.size - offset) as usize).min(buf.len());
                    r.read_exact(&mut buf[..want])
                        .map_err(|e| format!("{}: reading tar data: {e}", hdr.path))?;
                    fs.write(ino, offset, &buf[..want], time)
                        .map_err(|e| fs_error(&hdr.path, e))?;
                    offset += want as u64;
                }
                let rem = (hdr.size as usize) % TAR_BLOCK;
                if rem != 0 {
                    let mut pad = [0u8; TAR_BLOCK];
                    r.read_exact(&mut pad[..TAR_BLOCK - rem])
                        .map_err(|e| format!("{}: reading tar padding: {e}", hdr.path))?;
                }
                built.files += 1;
                built.bytes += hdr.size;
            }
            _ => {
                built.skipped += 1;
                skip_padded(&mut r, hdr.size)?;
            }
        }
    }

    Ok(built)
}

fn ensure_parents(
    fs: &mut Fs,
    parts: &[&str],
    owner_override: Option<(u32, u32)>,
    time: u64,
    built: &mut Built,
) -> Result<u32, String> {
    let (uid, gid) = owner_override.unwrap_or((0, 0));
    let mut dir = ROOT;
    for &part in parts {
        if let Some((ino, _)) = fs
            .lookup(dir, part.as_bytes())
            .map_err(|e| fs_error(part, e))?
        {
            let meta = fs.getattr(ino).map_err(|e| fs_error(part, e))?;
            if meta.mode & S_IFMT != S_IFDIR {
                return Err(format!("{part}: parent path is not a directory"));
            }
            dir = ino;
        } else {
            dir = fs
                .create(dir, part.as_bytes(), S_IFDIR | 0o755, uid, gid, 0, time)
                .map_err(|e| fs_error(part, e))?;
            built.directories += 1;
        }
    }
    Ok(dir)
}

fn remove_existing_non_dir(
    fs: &mut Fs,
    parent: u32,
    leaf: &str,
    full: &str,
    time: u64,
) -> Result<(), String> {
    if let Some((ino, _)) = fs
        .lookup(parent, leaf.as_bytes())
        .map_err(|e| fs_error(full, e))?
    {
        let meta = fs.getattr(ino).map_err(|e| fs_error(full, e))?;
        if meta.mode & S_IFMT == S_IFDIR {
            return Err(format!("{full}: file/directory collision"));
        }
        let unlinked = fs
            .unlink(parent, leaf.as_bytes(), false, time)
            .map_err(|e| fs_error(full, e))?;
        if unlinked.last {
            fs.release(unlinked.ino).map_err(|e| fs_error(full, e))?;
        }
    }
    Ok(())
}

fn clean_components(raw: &str) -> Result<Vec<&str>, String> {
    if raw.contains('\0') {
        return Err(format!("{raw:?}: tar path contains a NUL byte"));
    }
    let mut out = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                return Err(format!("{raw:?}: tar path must not contain '..'"));
            }
            p if p.len() > NAME_MAX => {
                return Err(format!("{raw:?}: path component exceeds {NAME_MAX} bytes"));
            }
            p => out.push(p),
        }
    }
    Ok(out)
}

struct HeaderIn {
    path: String,
    typeflag: u8,
    mode: u32,
    uid: u32,
    gid: u32,
    size: u64,
    mtime: u64,
    linkname: String,
}

fn read_next_header<R: Read>(
    r: &mut R,
    global_pax: &mut HashMap<String, String>,
) -> Result<Option<HeaderIn>, String> {
    let mut local_pax: HashMap<String, String> = HashMap::new();
    let mut gnu_longname: Option<String> = None;
    let mut gnu_longlink: Option<String> = None;

    loop {
        let mut block = [0u8; TAR_BLOCK];
        if !read_exact_or_eof(r, &mut block)? {
            return Ok(None);
        }
        if block.iter().all(|b| *b == 0) {
            // End-of-archive zero block; consume optional second zero block.
            let _ = read_exact_or_eof(r, &mut block);
            return Ok(None);
        }
        verify_checksum(&block)?;

        let typeflag = block[156];
        let raw_size = parse_number(&block[124..136])?;

        match typeflag {
            b'x' => {
                let data = read_meta_payload(r, raw_size, "PAX header")?;
                parse_pax(&data, &mut local_pax)?;
                continue;
            }
            b'g' => {
                let data = read_meta_payload(r, raw_size, "PAX global header")?;
                parse_pax(&data, global_pax)?;
                continue;
            }
            b'L' => {
                let data = read_meta_payload(r, raw_size, "GNU longname")?;
                let s = trim_nul(&data);
                gnu_longname = Some(
                    std::str::from_utf8(s)
                        .map_err(|_| "GNU longname is not UTF-8".to_string())?
                        .to_string(),
                );
                continue;
            }
            b'K' => {
                let data = read_meta_payload(r, raw_size, "GNU longlink")?;
                let s = trim_nul(&data);
                gnu_longlink = Some(
                    std::str::from_utf8(s)
                        .map_err(|_| "GNU longlink is not UTF-8".to_string())?
                        .to_string(),
                );
                continue;
            }
            _ => {}
        }

        let pax = |k: &str| -> Option<&str> {
            local_pax
                .get(k)
                .or_else(|| global_pax.get(k))
                .map(String::as_str)
        };

        let mut path = if let Some(p) = pax("path") {
            p.to_string()
        } else if let Some(p) = gnu_longname.take() {
            p
        } else {
            let name = parse_str(&block[0..100])?;
            let prefix = if &block[257..262] == b"ustar" {
                parse_str(&block[345..500])?
            } else {
                String::new()
            };
            if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            }
        };
        // Normalise accidental Windows separators only? No: POSIX paths may
        // not contain NUL, and tar paths are slash-separated.
        if path.ends_with('/') && typeflag == 0 {
            // V7 directory encoded with trailing slash.
            path = path.trim_end_matches('/').to_string();
        }

        let linkname = if let Some(l) = pax("linkpath") {
            l.to_string()
        } else if let Some(l) = gnu_longlink.take() {
            l
        } else {
            parse_str(&block[157..257])?
        };

        let mode = parse_number(&block[100..108])? as u32;
        let uid = match pax("uid") {
            Some(v) => v
                .parse::<u32>()
                .map_err(|_| format!("invalid PAX uid {v:?}"))?,
            None => u32::try_from(parse_number(&block[108..116])?)
                .map_err(|_| "tar uid exceeds 32 bits".to_string())?,
        };
        let gid = match pax("gid") {
            Some(v) => v
                .parse::<u32>()
                .map_err(|_| format!("invalid PAX gid {v:?}"))?,
            None => u32::try_from(parse_number(&block[116..124])?)
                .map_err(|_| "tar gid exceeds 32 bits".to_string())?,
        };
        let size = match pax("size") {
            Some(v) => v
                .parse::<u64>()
                .map_err(|_| format!("invalid PAX size {v:?}"))?,
            None => raw_size,
        };
        let mtime = match pax("mtime") {
            Some(v) => v
                .split('.')
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| format!("invalid PAX mtime {v:?}"))?,
            None => parse_number(&block[136..148])?,
        };

        let effective_type = if typeflag == 0 && block[..100].contains(&b'/') && path.is_empty() {
            b'5'
        } else {
            typeflag
        };

        return Ok(Some(HeaderIn {
            path,
            typeflag: effective_type,
            mode,
            uid,
            gid,
            size,
            mtime,
            linkname,
        }));
    }
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<bool, String> {
    let mut off = 0;
    while off < buf.len() {
        match r.read(&mut buf[off..]) {
            Ok(0) => {
                if off == 0 {
                    return Ok(false);
                }
                return Err("truncated tar header".into());
            }
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("reading tar: {e}")),
        }
    }
    Ok(true)
}

fn read_meta_payload<R: Read>(r: &mut R, size: u64, what: &str) -> Result<Vec<u8>, String> {
    if size > MAX_PAX_BLOCK {
        return Err(format!("{what} exceeds {MAX_PAX_BLOCK} bytes"));
    }
    let mut data = vec![0u8; size as usize];
    r.read_exact(&mut data)
        .map_err(|e| format!("reading {what}: {e}"))?;
    let rem = (size as usize) % TAR_BLOCK;
    if rem != 0 {
        let mut pad = [0u8; TAR_BLOCK];
        r.read_exact(&mut pad[..TAR_BLOCK - rem])
            .map_err(|e| format!("reading {what} padding: {e}"))?;
    }
    Ok(data)
}

fn parse_pax(data: &[u8], out: &mut HashMap<String, String>) -> Result<(), String> {
    let mut pos = 0;
    while pos < data.len() {
        let rest = &data[pos..];
        let Some(sp) = rest.iter().position(|b| *b == b' ') else {
            return Err("malformed PAX record: missing space".into());
        };
        let len: usize = std::str::from_utf8(&rest[..sp])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "malformed PAX record length".to_string())?;
        if len < sp + 2 || pos + len > data.len() {
            return Err("PAX record length out of bounds".into());
        }
        let rec = &rest[sp + 1..len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|b| *b == b'=') {
            let k =
                std::str::from_utf8(&rec[..eq]).map_err(|_| "PAX key is not UTF-8".to_string())?;
            let v = std::str::from_utf8(&rec[eq + 1..])
                .map_err(|_| format!("PAX value for {k} is not UTF-8"))?;
            out.insert(k.to_string(), v.to_string());
        }
        pos += len;
    }
    Ok(())
}

fn verify_checksum(block: &[u8; TAR_BLOCK]) -> Result<(), String> {
    let want = parse_number(&block[148..156])?;
    let mut sum = 0u64;
    for (i, &b) in block.iter().enumerate() {
        if (148..156).contains(&i) {
            sum += u64::from(b' ');
        } else {
            sum += u64::from(b);
        }
    }
    if sum != want {
        return Err(format!("bad tar header checksum (got {sum}, want {want})"));
    }
    Ok(())
}

fn parse_number(field: &[u8]) -> Result<u64, String> {
    // Base-256 (GNU binary) encoding for large values.
    if let Some(&first) = field.first()
        && first & 0x80 != 0
    {
        if first == 0xff {
            return Err("negative tar numeric field is not supported".into());
        }
        let mut val = u64::from(first & 0x7f);
        for &b in &field[1..] {
            val = val
                .checked_shl(8)
                .and_then(|v| v.checked_add(u64::from(b)))
                .ok_or_else(|| "tar numeric field overflow".to_string())?;
        }
        return Ok(val);
    }
    let s = std::str::from_utf8(trim_nul(field))
        .map_err(|_| "tar numeric field is not ASCII".to_string())?
        .trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| format!("invalid octal tar field {s:?}"))
}

fn parse_str(field: &[u8]) -> Result<String, String> {
    let s = trim_nul(field);
    std::str::from_utf8(s)
        .map(str::to_string)
        .map_err(|_| "tar string field is not UTF-8".to_string())
}

fn trim_nul(field: &[u8]) -> &[u8] {
    match field.iter().position(|b| *b == 0) {
        Some(n) => &field[..n],
        None => field,
    }
}

fn skip_padded<R: Seek>(r: &mut R, size: u64) -> Result<(), String> {
    if size == 0 {
        return Ok(());
    }
    let padded = size.next_multiple_of(TAR_BLOCK as u64);
    let delta = i64::try_from(padded).map_err(|_| "tar entry size overflow".to_string())?;
    r.seek(SeekFrom::Current(delta))
        .map_err(|e| format!("seeking past tar data: {e}"))?;
    Ok(())
}

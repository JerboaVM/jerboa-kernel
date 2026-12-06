//! The manifest of an image: what to run and how.
//!
//! An image is a disk with a Burrow file system and, next to its
//! superblock, this: the program, its arguments and environment, where it
//! starts, who it runs as, and the capabilities it asks for. It is written
//! when the image is made and never by the kernel, and it is outside the
//! file system: the application cannot reach it, so what an image may do
//! is what its builder said and what its signature covers.
//!
//! The format is a header and a list of records, each a kind, a length and
//! bytes. A reader skips kinds it does not know when their high bit says
//! they are optional and refuses the image otherwise: an old kernel must
//! not run an image that needs what it lacks.
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 8 | `JRBMANIF` |
//! | 8 | 4 | version (1) |
//! | 12 | 4 | bytes of records |
//! | 16 | 4 | CRC-32C of the records |
//! | 20 | … | records: kind `u16`, zero `u16`, length `u32`, bytes |

use alloc::string::String;
use alloc::vec::Vec;

use crate::block::{BlockDevice, IoError, SECTOR};
use crate::burrow::format::{crc32c, sum_matches};

pub const MAGIC: [u8; 8] = *b"JRBMANIF";
pub const VERSION: u32 = 1;
const HEADER: usize = 20;

/// The room an image has for its manifest: the rest of each of the two
/// blocks whose first sector is a copy of the superblock.
pub const ROOM: usize = 7 * SECTOR;
/// The most the records can take.
pub const MAX_RECORDS: usize = ROOM - HEADER;
/// The first sector of each copy.
const COPIES: [u64; 2] = [1, 9];

const PROGRAM: u16 = 1;
const ARGUMENT: u16 = 2;
const ENVIRONMENT: u16 = 3;
const DIRECTORY: u16 = 4;
const USER: u16 = 5;
const FORK: u16 = 6;
/// Kinds from here on may be skipped by a reader that does not know them.
const OPTIONAL: u16 = 0x8000;

/// What an image says about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    /// The path of the program in the image; none for a disk that is only
    /// data, or whose program the host names.
    pub program: Option<String>,
    /// The arguments after the program's name.
    pub args: Vec<String>,
    /// `KEY=VALUE`, in order.
    pub env: Vec<String>,
    /// The directory the program starts in; `/` if none.
    pub cwd: Option<String>,
    /// The user and group the program runs as; root if none.
    pub user: Option<(u32, u32)>,
    /// The `fork` capability: the most processes at once, the first
    /// included. None, and a number below 2, is a program that cannot
    /// make processes.
    pub fork: Option<u32>,
}

/// Why a manifest is not one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a manifest at all.
    Magic,
    /// A version this code does not read.
    Version(u32),
    /// Shorter than it says, or longer than an image has room for.
    Length,
    /// The records are not the ones that were written.
    Checksum,
    /// A record this code must understand and does not.
    Unknown(u16),
    /// A record of a kind there is one of, twice.
    Repeated(u16),
    /// A record whose bytes are not what its kind holds.
    Record(u16),
    /// Does not fit in the image's room for it.
    TooLong,
}

fn text(kind: u16, bytes: &[u8]) -> Result<String, Error> {
    if bytes.contains(&0) {
        return Err(Error::Record(kind));
    }
    core::str::from_utf8(bytes)
        .map(String::from)
        .map_err(|_| Error::Record(kind))
}

fn path(kind: u16, bytes: &[u8]) -> Result<String, Error> {
    let path = text(kind, bytes)?;
    if !path.starts_with('/') {
        return Err(Error::Record(kind));
    }
    Ok(path)
}

fn once<T>(slot: &mut Option<T>, kind: u16, value: T) -> Result<(), Error> {
    if slot.replace(value).is_some() {
        return Err(Error::Repeated(kind));
    }
    Ok(())
}

impl Manifest {
    /// Reads a manifest from bytes that begin with one. What follows it is
    /// not looked at.
    pub fn decode(bytes: &[u8]) -> Result<Manifest, Error> {
        if bytes.len() < HEADER || bytes[..8] != MAGIC {
            return Err(Error::Magic);
        }
        let word = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        if word(8) != VERSION {
            return Err(Error::Version(word(8)));
        }
        let len = word(12) as usize;
        if len > MAX_RECORDS || len > bytes.len() - HEADER {
            return Err(Error::Length);
        }
        let mut records = &bytes[HEADER..HEADER + len];
        // Under the fuzzer every checksum is good, so it reaches the records.
        if !sum_matches(u64::from(word(16)), || u64::from(crc32c(0, records))) {
            return Err(Error::Checksum);
        }
        let mut m = Manifest::default();
        while !records.is_empty() {
            if records.len() < 8 {
                return Err(Error::Length);
            }
            let kind = u16::from_le_bytes([records[0], records[1]]);
            let len = u32::from_le_bytes([records[4], records[5], records[6], records[7]]) as usize;
            if records[2] != 0 || records[3] != 0 {
                return Err(Error::Record(kind));
            }
            if len > records.len() - 8 {
                return Err(Error::Length);
            }
            let body = &records[8..8 + len];
            records = &records[8 + len..];
            match kind {
                PROGRAM => once(&mut m.program, kind, path(kind, body)?)?,
                ARGUMENT => m.args.push(text(kind, body)?),
                ENVIRONMENT => {
                    let pair = text(kind, body)?;
                    // A name, and it cannot be empty.
                    if !pair.split_once('=').is_some_and(|(k, _)| !k.is_empty()) {
                        return Err(Error::Record(kind));
                    }
                    m.env.push(pair);
                }
                DIRECTORY => once(&mut m.cwd, kind, path(kind, body)?)?,
                USER => {
                    let Ok(b) = <[u8; 8]>::try_from(body) else {
                        return Err(Error::Record(kind));
                    };
                    let uid = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    let gid = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                    once(&mut m.user, kind, (uid, gid))?;
                }
                FORK => {
                    let Ok(b) = <[u8; 4]>::try_from(body) else {
                        return Err(Error::Record(kind));
                    };
                    once(&mut m.fork, kind, u32::from_le_bytes(b))?;
                }
                _ if kind & OPTIONAL != 0 => {}
                _ => return Err(Error::Unknown(kind)),
            }
        }
        Ok(m)
    }

    /// Writes the manifest as [`decode`](Self::decode) reads it. Refuses
    /// what `decode` would refuse, and what does not fit.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut records = Vec::new();
        let mut put = |kind: u16, body: &[u8]| {
            records.extend_from_slice(&kind.to_le_bytes());
            records.extend_from_slice(&[0, 0]);
            records.extend_from_slice(&(body.len() as u32).to_le_bytes());
            records.extend_from_slice(body);
        };
        if let Some(program) = &self.program {
            put(PROGRAM, program.as_bytes());
        }
        for arg in &self.args {
            put(ARGUMENT, arg.as_bytes());
        }
        for pair in &self.env {
            put(ENVIRONMENT, pair.as_bytes());
        }
        if let Some(cwd) = &self.cwd {
            put(DIRECTORY, cwd.as_bytes());
        }
        if let Some((uid, gid)) = self.user {
            let mut body = [0u8; 8];
            body[..4].copy_from_slice(&uid.to_le_bytes());
            body[4..].copy_from_slice(&gid.to_le_bytes());
            put(USER, &body);
        }
        if let Some(fork) = self.fork {
            put(FORK, &fork.to_le_bytes());
        }
        if records.len() > MAX_RECORDS {
            return Err(Error::TooLong);
        }
        let mut out = Vec::with_capacity(HEADER + records.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32c(0, &records).to_le_bytes());
        out.extend_from_slice(&records);
        // The same rules for what is written as for what is read.
        Self::decode(&out)?;
        Ok(out)
    }
}

/// What reading the manifest of a disk can end in, besides a manifest.
#[derive(Debug, PartialEq, Eq)]
pub enum LoadError {
    Io(IoError),
    /// Both copies are there and neither can be read.
    Bad(Error),
}

/// Reads the manifest of the image on `dev`: the first copy that is whole.
/// `None` if the image has none, which is every disk that is only data.
pub fn load(dev: &dyn BlockDevice) -> Result<Option<Manifest>, LoadError> {
    let mut area = [0u8; ROOM];
    let mut bad = None;
    for first in COPIES {
        if first + (ROOM / SECTOR) as u64 > dev.sectors() {
            continue;
        }
        dev.read(first, &mut area).map_err(LoadError::Io)?;
        match Manifest::decode(&area) {
            Ok(m) => return Ok(Some(m)),
            // Zeros, or whatever else was there: no manifest in this copy.
            Err(Error::Magic) => {}
            Err(e) => bad = Some(e),
        }
    }
    match bad {
        Some(e) => Err(LoadError::Bad(e)),
        None => Ok(None),
    }
}

/// Writes the manifest of the image on `dev`, both copies, or clears it
/// with `None`. For the tools that make images: the kernel never calls it.
pub fn store(dev: &dyn BlockDevice, manifest: Option<&Manifest>) -> Result<(), LoadError> {
    let mut area = [0u8; ROOM];
    if let Some(m) = manifest {
        let bytes = m.encode().map_err(LoadError::Bad)?;
        area[..bytes.len()].copy_from_slice(&bytes);
    }
    for first in COPIES {
        dev.write(first, &area).map_err(LoadError::Io)?;
    }
    dev.flush().map_err(LoadError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::crash::MemDisk;
    use std::string::ToString;
    use std::vec;

    fn full() -> Manifest {
        Manifest {
            program: Some("/usr/bin/server".to_string()),
            args: vec!["--port".to_string(), "80".to_string(), String::new()],
            env: vec!["PATH=/usr/bin:/bin".to_string(), "EMPTY=".to_string()],
            cwd: Some("/srv".to_string()),
            user: Some((999, 998)),
            fork: Some(128),
        }
    }

    fn sealed(records: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32c(0, records).to_le_bytes());
        out.extend_from_slice(records);
        out
    }

    fn record(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&kind.to_le_bytes());
        r.extend_from_slice(&[0, 0]);
        r.extend_from_slice(&(body.len() as u32).to_le_bytes());
        r.extend_from_slice(body);
        r
    }

    #[test]
    fn what_is_written_is_read() {
        for m in [full(), Manifest::default()] {
            let bytes = m.encode().unwrap();
            assert_eq!(Manifest::decode(&bytes).unwrap(), m);
            // And bytes after it are nobody's business.
            let mut longer = bytes.clone();
            longer.extend_from_slice(&[0xaa; 100]);
            assert_eq!(Manifest::decode(&longer).unwrap(), m);
        }
    }

    #[test]
    fn every_cut_and_every_flipped_bit_is_refused() {
        let bytes = full().encode().unwrap();
        for len in 0..bytes.len() {
            assert!(Manifest::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        for at in 0..bytes.len() {
            for bit in 0..8 {
                let mut b = bytes.clone();
                b[at] ^= 1 << bit;
                assert!(Manifest::decode(&b).is_err(), "bit {bit} of byte {at}");
            }
        }
    }

    #[test]
    fn a_kind_from_the_future_is_skipped_only_if_it_says_so() {
        let mut records = record(PROGRAM, b"/bin/a");
        records.extend(record(0x8123, b"whatever a later tool wrote"));
        records.extend(record(ARGUMENT, b"x"));
        let m = Manifest::decode(&sealed(&records)).unwrap();
        assert_eq!(m.program.as_deref(), Some("/bin/a"));
        assert_eq!(m.args, ["x"]);
        records.extend(record(0x0123, b"something this kernel must do"));
        assert_eq!(
            Manifest::decode(&sealed(&records)),
            Err(Error::Unknown(0x0123))
        );
    }

    #[test]
    fn records_that_make_no_sense_are_refused() {
        let cases: [(Vec<u8>, Error); 11] = [
            (record(PROGRAM, b"bin/relative"), Error::Record(PROGRAM)),
            (record(PROGRAM, b"/bin/a\0b"), Error::Record(PROGRAM)),
            (record(PROGRAM, b"/bin/\xff"), Error::Record(PROGRAM)),
            (record(ARGUMENT, b"a\0"), Error::Record(ARGUMENT)),
            (record(ENVIRONMENT, b"NOVALUE"), Error::Record(ENVIRONMENT)),
            (record(ENVIRONMENT, b"=value"), Error::Record(ENVIRONMENT)),
            (record(DIRECTORY, b"srv"), Error::Record(DIRECTORY)),
            (record(USER, &[0; 7]), Error::Record(USER)),
            (record(FORK, &[0; 5]), Error::Record(FORK)),
            (
                [record(PROGRAM, b"/a"), record(PROGRAM, b"/b")].concat(),
                Error::Repeated(PROGRAM),
            ),
            (
                [record(FORK, &[2, 0, 0, 0]), record(FORK, &[2, 0, 0, 0])].concat(),
                Error::Repeated(FORK),
            ),
        ];
        for (records, why) in cases {
            assert_eq!(Manifest::decode(&sealed(&records)), Err(why));
        }
        // A record that says it is longer than what is left, and a tail
        // too short to be a record.
        let mut long = record(ARGUMENT, b"abc");
        long[4] = 200;
        assert_eq!(Manifest::decode(&sealed(&long)), Err(Error::Length));
        assert_eq!(Manifest::decode(&sealed(&[2, 0, 0])), Err(Error::Length));
        // Reserved bytes are zero until they mean something.
        let mut reserved = record(ARGUMENT, b"abc");
        reserved[2] = 1;
        assert_eq!(
            Manifest::decode(&sealed(&reserved)),
            Err(Error::Record(ARGUMENT))
        );
    }

    #[test]
    fn what_cannot_be_read_back_is_not_written() {
        let mut m = full();
        m.program = Some("relative".to_string());
        assert_eq!(m.encode(), Err(Error::Record(PROGRAM)));
        let mut m = full();
        m.env.push("NOEQUALS".to_string());
        assert_eq!(m.encode(), Err(Error::Record(ENVIRONMENT)));
        let mut m = full();
        m.args.push("x".repeat(MAX_RECORDS));
        assert_eq!(m.encode(), Err(Error::TooLong));
        // Exactly what fits, fits.
        let mut m = Manifest::default();
        m.args.push("x".repeat(MAX_RECORDS - 8));
        assert_eq!(m.encode().unwrap().len(), ROOM);
    }

    #[test]
    fn a_disk_keeps_two_copies_and_one_is_enough() {
        let disk = MemDisk::new(64);
        assert_eq!(load(&disk), Ok(None));
        // The superblock's sectors are not the manifest's.
        disk.write(0, &[0x11; SECTOR]).unwrap();
        disk.write(8, &[0x22; SECTOR]).unwrap();
        store(&disk, Some(&full())).unwrap();
        let mut sector = [0u8; SECTOR];
        disk.read(0, &mut sector).unwrap();
        assert_eq!(sector, [0x11; SECTOR]);
        disk.read(8, &mut sector).unwrap();
        assert_eq!(sector, [0x22; SECTOR]);
        assert_eq!(load(&disk), Ok(Some(full())));
        // The first copy torn: the second answers.
        disk.write(1, &[0xff; SECTOR]).unwrap();
        assert_eq!(load(&disk), Ok(Some(full())));
        // Both gone wrong is an error, not "no manifest": an image that
        // had one must not start as if it had none.
        let mut second = [0u8; SECTOR];
        disk.read(9, &mut second).unwrap();
        second[30] ^= 1;
        disk.write(9, &second).unwrap();
        assert!(matches!(load(&disk), Err(LoadError::Bad(_))));
        store(&disk, None).unwrap();
        assert_eq!(load(&disk), Ok(None));
    }
}

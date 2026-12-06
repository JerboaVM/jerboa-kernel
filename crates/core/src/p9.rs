//! 9P2000.L, the client's side: the requests a client writes and the
//! answers it reads.
//!
//! No transport and no files here: bytes out, bytes in. An answer comes
//! from the host and is read as what it is, input: every length is
//! checked against the bytes that are there, and an answer of the wrong
//! type, with the wrong tag, or shorter than it says is refused, never
//! believed in part.
//!
//! Every message is `size[4] type[1] tag[2]` and then its fields, little
//! endian; a string is `len[2]` and its bytes.

use alloc::vec::Vec;

/// The protocol this client speaks and no other.
pub const VERSION: &[u8] = b"9P2000.L";
/// "No fid": the `afid` of an attach without authentication.
pub const NOFID: u32 = u32::MAX;
/// The tag of `Tversion`.
pub const NOTAG: u16 = u16::MAX;
/// What a message has before its fields.
pub const HEADER: usize = 7;
/// What a `Twrite` has before its data, and an `Rread` before its.
pub const IO_HEADER: usize = HEADER + 4 + 8 + 4;
/// The most names one `Twalk` carries.
pub const WALK_MAX: usize = 16;

const RLERROR: u8 = 7;
const TSTATFS: u8 = 8;
const TLOPEN: u8 = 12;
const TLCREATE: u8 = 14;
const TSYMLINK: u8 = 16;
const TREADLINK: u8 = 22;
const TGETATTR: u8 = 24;
const TSETATTR: u8 = 26;
const TREADDIR: u8 = 40;
const TFSYNC: u8 = 50;
const TLINK: u8 = 70;
const TMKDIR: u8 = 72;
const TRENAMEAT: u8 = 74;
const TUNLINKAT: u8 = 76;
const TVERSION: u8 = 100;
const TATTACH: u8 = 104;
const TWALK: u8 = 110;
const TREAD: u8 = 116;
const TWRITE: u8 = 118;
const TCLUNK: u8 = 120;

/// `Tgetattr`: everything `stat` reports.
pub const GETATTR_BASIC: u64 = 0x7ff;

/// `Tsetattr`: which fields are set.
pub const SET_MODE: u32 = 1;
pub const SET_UID: u32 = 2;
pub const SET_GID: u32 = 4;
pub const SET_SIZE: u32 = 8;
pub const SET_ATIME: u32 = 0x10;
pub const SET_MTIME: u32 = 0x20;
/// The time given, not the server's clock.
pub const SET_ATIME_SET: u32 = 0x80;
pub const SET_MTIME_SET: u32 = 0x100;

/// `Tunlinkat`: the name is a directory's.
pub const AT_REMOVEDIR: u32 = 0x200;

/// Why an answer was not what was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The host refused, with this Linux error number.
    Host(u32),
    /// The answer breaks the protocol: too short, of another type or for
    /// another request.
    Malformed,
}

/// What the server tells files apart by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Qid {
    /// `QTDIR`, `QTSYMLINK` or 0 for a file.
    pub kind: u8,
    /// Changes when the file does.
    pub version: u32,
    /// The same for the same file, whatever its names.
    pub path: u64,
}

pub const QTDIR: u8 = 0x80;
pub const QTSYMLINK: u8 = 0x02;

impl Qid {
    pub fn is_dir(&self) -> bool {
        self.kind & QTDIR != 0
    }

    pub fn is_symlink(&self) -> bool {
        self.kind & QTSYMLINK != 0
    }
}

/// The answer to `Tgetattr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attr {
    pub qid: Qid,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub rdev: u64,
    pub size: u64,
    pub blksize: u64,
    pub blocks: u64,
    /// Nanoseconds since the epoch.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

/// The answer to `Tstatfs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Statfs {
    pub kind: u32,
    pub bsize: u32,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub fsid: u64,
    pub namelen: u32,
}

/// One entry of a directory, as `Rreaddir` carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub qid: Qid,
    /// What to ask for to get the entries after this one.
    pub next: u64,
    /// The `d_type` of Linux.
    pub kind: u8,
    pub name: Vec<u8>,
}

/// What `Tsetattr` changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetAttr {
    pub valid: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    /// Nanoseconds since the epoch.
    pub atime: u64,
    pub mtime: u64,
}

// ------------------------------------------------------------- requests

/// A request being written.
struct Request(Vec<u8>);

impl Request {
    fn new(kind: u8, tag: u16) -> Self {
        let mut bytes = Vec::with_capacity(64);
        bytes.extend_from_slice(&[0; 4]);
        bytes.push(kind);
        bytes.extend_from_slice(&tag.to_le_bytes());
        Request(bytes)
    }

    fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    fn u64(mut self, value: u64) -> Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    /// A string. Longer than a string can say is cut: the caller has
    /// refused such a name before it gets here.
    fn str(mut self, text: &[u8]) -> Self {
        let text = &text[..text.len().min(usize::from(u16::MAX))];
        self.0.extend_from_slice(&(text.len() as u16).to_le_bytes());
        self.0.extend_from_slice(text);
        self
    }

    fn finish(mut self) -> Vec<u8> {
        let size = self.0.len() as u32;
        self.0[..4].copy_from_slice(&size.to_le_bytes());
        self.0
    }
}

pub fn version(msize: u32) -> Vec<u8> {
    Request::new(TVERSION, NOTAG)
        .u32(msize)
        .str(VERSION)
        .finish()
}

pub fn attach(tag: u16, fid: u32) -> Vec<u8> {
    Request::new(TATTACH, tag)
        .u32(fid)
        .u32(NOFID)
        .str(b"root")
        .str(b"")
        .u32(0)
        .finish()
}

/// Walks from `fid` through `names`, at most [`WALK_MAX`] of them, and
/// makes `newfid` name where it ends. With no names, `newfid` is another
/// name for what `fid` names.
pub fn walk(tag: u16, fid: u32, newfid: u32, names: &[&[u8]]) -> Vec<u8> {
    let names = &names[..names.len().min(WALK_MAX)];
    let mut r = Request::new(TWALK, tag).u32(fid).u32(newfid);
    r.0.extend_from_slice(&(names.len() as u16).to_le_bytes());
    for name in names {
        r = r.str(name);
    }
    r.finish()
}

pub fn lopen(tag: u16, fid: u32, flags: u32) -> Vec<u8> {
    Request::new(TLOPEN, tag).u32(fid).u32(flags).finish()
}

pub fn lcreate(tag: u16, fid: u32, name: &[u8], flags: u32, mode: u32) -> Vec<u8> {
    Request::new(TLCREATE, tag)
        .u32(fid)
        .str(name)
        .u32(flags)
        .u32(mode)
        .u32(0)
        .finish()
}

pub fn read(tag: u16, fid: u32, offset: u64, count: u32) -> Vec<u8> {
    Request::new(TREAD, tag)
        .u32(fid)
        .u64(offset)
        .u32(count)
        .finish()
}

/// The header of a `Twrite` of `count` bytes: the data follows it, and
/// the size it says counts the data.
pub fn write_header(tag: u16, fid: u32, offset: u64, count: u32) -> [u8; IO_HEADER] {
    let mut out = [0u8; IO_HEADER];
    out[..4].copy_from_slice(&(IO_HEADER as u32 + count).to_le_bytes());
    out[4] = TWRITE;
    out[5..7].copy_from_slice(&tag.to_le_bytes());
    out[7..11].copy_from_slice(&fid.to_le_bytes());
    out[11..19].copy_from_slice(&offset.to_le_bytes());
    out[19..23].copy_from_slice(&count.to_le_bytes());
    out
}

pub fn clunk(tag: u16, fid: u32) -> Vec<u8> {
    Request::new(TCLUNK, tag).u32(fid).finish()
}

pub fn getattr(tag: u16, fid: u32) -> Vec<u8> {
    Request::new(TGETATTR, tag)
        .u32(fid)
        .u64(GETATTR_BASIC)
        .finish()
}

pub fn setattr(tag: u16, fid: u32, set: &SetAttr) -> Vec<u8> {
    Request::new(TSETATTR, tag)
        .u32(fid)
        .u32(set.valid)
        .u32(set.mode)
        .u32(set.uid)
        .u32(set.gid)
        .u64(set.size)
        .u64(set.atime / 1_000_000_000)
        .u64(set.atime % 1_000_000_000)
        .u64(set.mtime / 1_000_000_000)
        .u64(set.mtime % 1_000_000_000)
        .finish()
}

pub fn readdir(tag: u16, fid: u32, offset: u64, count: u32) -> Vec<u8> {
    Request::new(TREADDIR, tag)
        .u32(fid)
        .u64(offset)
        .u32(count)
        .finish()
}

pub fn statfs(tag: u16, fid: u32) -> Vec<u8> {
    Request::new(TSTATFS, tag).u32(fid).finish()
}

pub fn mkdir(tag: u16, dir: u32, name: &[u8], mode: u32) -> Vec<u8> {
    Request::new(TMKDIR, tag)
        .u32(dir)
        .str(name)
        .u32(mode)
        .u32(0)
        .finish()
}

pub fn unlinkat(tag: u16, dir: u32, name: &[u8], flags: u32) -> Vec<u8> {
    Request::new(TUNLINKAT, tag)
        .u32(dir)
        .str(name)
        .u32(flags)
        .finish()
}

pub fn renameat(tag: u16, old_dir: u32, old: &[u8], new_dir: u32, new: &[u8]) -> Vec<u8> {
    Request::new(TRENAMEAT, tag)
        .u32(old_dir)
        .str(old)
        .u32(new_dir)
        .str(new)
        .finish()
}

pub fn symlink(tag: u16, dir: u32, name: &[u8], target: &[u8]) -> Vec<u8> {
    Request::new(TSYMLINK, tag)
        .u32(dir)
        .str(name)
        .str(target)
        .u32(0)
        .finish()
}

pub fn readlink(tag: u16, fid: u32) -> Vec<u8> {
    Request::new(TREADLINK, tag).u32(fid).finish()
}

pub fn link(tag: u16, dir: u32, fid: u32, name: &[u8]) -> Vec<u8> {
    Request::new(TLINK, tag)
        .u32(dir)
        .u32(fid)
        .str(name)
        .finish()
}

pub fn fsync(tag: u16, fid: u32, data_only: bool) -> Vec<u8> {
    Request::new(TFSYNC, tag)
        .u32(fid)
        .u32(u32::from(data_only))
        .finish()
}

/// The type of the answer to the request `request` starts with, and its
/// tag: what [`Reply::of`] is to be asked for.
pub fn expects(request: &[u8]) -> Option<(u8, u16)> {
    let kind = *request.get(4)?;
    let tag = u16::from_le_bytes([*request.get(5)?, *request.get(6)?]);
    Some((kind.checked_add(1)?, tag))
}

// -------------------------------------------------------------- answers

/// The fields of an answer, read in order.
pub struct Reply<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reply<'a> {
    /// The answer in `bytes` to a request that expects type `kind` with
    /// `tag`. `bytes` is what the device wrote, and may be longer than
    /// the message; it is never read past what the message says it is.
    pub fn of(bytes: &'a [u8], kind: u8, tag: u16) -> Result<Reply<'a>, Error> {
        if bytes.len() < HEADER {
            return Err(Error::Malformed);
        }
        let size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        if size < HEADER || size > bytes.len() {
            return Err(Error::Malformed);
        }
        let mut reply = Reply {
            bytes: &bytes[..size],
            at: HEADER,
        };
        if u16::from_le_bytes([bytes[5], bytes[6]]) != tag {
            return Err(Error::Malformed);
        }
        if bytes[4] == RLERROR {
            return Err(Error::Host(reply.u32()?));
        }
        if bytes[4] != kind {
            return Err(Error::Malformed);
        }
        Ok(reply)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(len).ok_or(Error::Malformed)?;
        let bytes = self.bytes.get(self.at..end).ok_or(Error::Malformed)?;
        self.at = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        let b = self.take(8)?;
        let mut raw = [0u8; 8];
        raw.copy_from_slice(b);
        Ok(u64::from_le_bytes(raw))
    }

    fn str(&mut self) -> Result<&'a [u8], Error> {
        let len = usize::from(self.u16()?);
        self.take(len)
    }

    fn qid(&mut self) -> Result<Qid, Error> {
        Ok(Qid {
            kind: self.u8()?,
            version: self.u32()?,
            path: self.u64()?,
        })
    }

    /// Seconds and nanoseconds as one count of nanoseconds; a time no
    /// such count holds is the latest one that it does.
    fn time(&mut self) -> Result<u64, Error> {
        let (sec, nsec) = (self.u64()?, self.u64()?);
        Ok(sec
            .saturating_mul(1_000_000_000)
            .saturating_add(nsec.min(999_999_999)))
    }

    /// `Rversion`: the size of message the server takes, and whether it
    /// speaks this client's protocol.
    pub fn version(mut self) -> Result<(u32, bool), Error> {
        let msize = self.u32()?;
        Ok((msize, self.str()? == VERSION))
    }

    /// An answer that is one qid: `Rattach`, `Rmkdir`, `Rsymlink`.
    pub fn one_qid(mut self) -> Result<Qid, Error> {
        self.qid()
    }

    /// `Rlopen` and `Rlcreate`. The unit of I/O is not read: the
    /// server's is always "whatever fits a message".
    pub fn opened(mut self) -> Result<Qid, Error> {
        let qid = self.qid()?;
        self.u32()?;
        Ok(qid)
    }

    /// `Rwalk`: the qid of every name that was there, in order. Fewer
    /// than were asked for means the walk stopped at the next one, and
    /// the new fid was not made.
    pub fn walk(mut self) -> Result<Vec<Qid>, Error> {
        let count = usize::from(self.u16()?);
        if count > WALK_MAX {
            return Err(Error::Malformed);
        }
        (0..count).map(|_| self.qid()).collect()
    }

    /// `Rread`: the data. No more than `asked` bytes, whatever the
    /// answer says: more is not something that was asked for.
    pub fn read(mut self, asked: usize) -> Result<&'a [u8], Error> {
        let count = self.u32()? as usize;
        if count > asked {
            return Err(Error::Malformed);
        }
        self.take(count)
    }

    /// `Rwrite`: how much was written, which is no more than `asked`.
    pub fn written(mut self, asked: usize) -> Result<usize, Error> {
        let count = self.u32()? as usize;
        if count > asked {
            return Err(Error::Malformed);
        }
        Ok(count)
    }

    pub fn getattr(mut self) -> Result<Attr, Error> {
        // Which fields are valid: all the ones asked for, by contract.
        self.u64()?;
        Ok(Attr {
            qid: self.qid()?,
            mode: self.u32()?,
            uid: self.u32()?,
            gid: self.u32()?,
            nlink: self.u64()?,
            rdev: self.u64()?,
            size: self.u64()?,
            blksize: self.u64()?,
            blocks: self.u64()?,
            atime: self.time()?,
            mtime: self.time()?,
            ctime: self.time()?,
        })
    }

    pub fn statfs(mut self) -> Result<Statfs, Error> {
        Ok(Statfs {
            kind: self.u32()?,
            bsize: self.u32()?,
            blocks: self.u64()?,
            bfree: self.u64()?,
            bavail: self.u64()?,
            files: self.u64()?,
            ffree: self.u64()?,
            fsid: self.u64()?,
            namelen: self.u32()?,
        })
    }

    /// `Rreaddir`: the entries, each with a name a directory can hold.
    /// An entry cut short by the end of the data, or whose name is empty
    /// or has a `/` or a NUL in it, makes the whole answer malformed: a
    /// directory read in part would look like a directory with less in
    /// it.
    pub fn readdir(mut self, asked: usize) -> Result<Vec<DirEntry>, Error> {
        let count = self.u32()? as usize;
        if count > asked {
            return Err(Error::Malformed);
        }
        let mut data = Reply {
            bytes: self.take(count)?,
            at: 0,
        };
        let mut entries = Vec::new();
        while data.at < data.bytes.len() {
            let (qid, next, kind) = (data.qid()?, data.u64()?, data.u8()?);
            let name = data.str()?;
            if name.is_empty() || name.len() > 255 || name.iter().any(|b| *b == b'/' || *b == 0) {
                return Err(Error::Malformed);
            }
            entries.push(DirEntry {
                qid,
                next,
                kind,
                name: name.to_vec(),
            });
        }
        Ok(entries)
    }

    /// `Rreadlink`: where the link leads.
    pub fn readlink(mut self) -> Result<&'a [u8], Error> {
        self.str()
    }

    /// An answer with nothing in it: `Rclunk`, `Rsetattr`, `Rfsync`,
    /// `Runlinkat`, `Rrenameat`, `Rlink`.
    pub fn nothing(self) -> Result<(), Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn reply(kind: u8, tag: u16, body: &[u8]) -> Vec<u8> {
        let mut out = ((HEADER + body.len()) as u32).to_le_bytes().to_vec();
        out.push(kind);
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    fn qid_bytes(kind: u8, version: u32, path: u64) -> Vec<u8> {
        let mut out = vec![kind];
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&path.to_le_bytes());
        out
    }

    #[test]
    fn requests_are_the_bytes_the_protocol_says() {
        assert_eq!(
            version(8192),
            [
                21, 0, 0, 0, 100, 0xff, 0xff, 0, 0x20, 0, 0, 8, 0, b'9', b'P', b'2', b'0', b'0',
                b'0', b'.', b'L'
            ]
        );
        assert_eq!(
            walk(3, 1, 2, &[b"a", b"bc"]),
            [
                24, 0, 0, 0, 110, 3, 0, 1, 0, 0, 0, 2, 0, 0, 0, 2, 0, 1, 0, b'a', 2, 0, b'b', b'c'
            ]
        );
        assert_eq!(clunk(9, 7), [11, 0, 0, 0, 120, 9, 0, 7, 0, 0, 0]);
        let header = write_header(1, 5, 0x1_0000_0000, 3);
        assert_eq!(
            header,
            [
                26, 0, 0, 0, 118, 1, 0, 5, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0
            ]
        );
        assert_eq!(expects(&clunk(9, 7)), Some((121, 9)));
        assert_eq!(expects(&[1, 2, 3]), None);
    }

    #[test]
    fn a_walk_of_more_names_than_fit_is_cut_not_overflowed() {
        let names: Vec<&[u8]> = (0..40).map(|_| &b"n"[..]).collect();
        let request = walk(1, 0, 1, &names);
        assert_eq!(u16::from_le_bytes([request[15], request[16]]), 16);
        assert_eq!(request.len(), 17 + 16 * 3);
    }

    #[test]
    fn an_error_from_the_host_is_its_number() {
        let bytes = reply(RLERROR, 4, &2u32.to_le_bytes());
        assert_eq!(Reply::of(&bytes, 111, 4).err(), Some(Error::Host(2)));
        // An error that does not say which.
        let bytes = reply(RLERROR, 4, &[2, 0]);
        assert_eq!(Reply::of(&bytes, 111, 4).err(), Some(Error::Malformed));
    }

    #[test]
    fn an_answer_of_another_type_tag_or_size_is_refused() {
        let good = reply(121, 4, &[]);
        assert!(Reply::of(&good, 121, 4).is_ok());
        assert_eq!(Reply::of(&good, 121, 5).err(), Some(Error::Malformed));
        assert_eq!(Reply::of(&good, 111, 4).err(), Some(Error::Malformed));
        assert_eq!(Reply::of(&good[..6], 121, 4).err(), Some(Error::Malformed));
        // A size that claims more than the device wrote.
        let mut long = good.clone();
        long[0] = 200;
        assert_eq!(Reply::of(&long, 121, 4).err(), Some(Error::Malformed));
        // A size smaller than a header.
        let mut short = good;
        short[0] = 3;
        assert_eq!(Reply::of(&short, 121, 4).err(), Some(Error::Malformed));
    }

    #[test]
    fn what_follows_the_message_in_the_buffer_is_not_read() {
        let mut body = 1u16.to_le_bytes().to_vec();
        body.extend_from_slice(&qid_bytes(QTDIR, 1, 99));
        let mut bytes = reply(111, 1, &body);
        // The size says one qid; the count is then changed to two, and
        // a second qid sits after the message.
        bytes[7] = 2;
        bytes.extend_from_slice(&qid_bytes(0, 0, 5));
        assert_eq!(
            Reply::of(&bytes, 111, 1).unwrap().walk().err(),
            Some(Error::Malformed)
        );
    }

    #[test]
    fn a_walk_answers_with_the_names_it_found() {
        let mut body = 2u16.to_le_bytes().to_vec();
        body.extend_from_slice(&qid_bytes(QTDIR, 1, 10));
        body.extend_from_slice(&qid_bytes(QTSYMLINK, 2, 11));
        let bytes = reply(111, 1, &body);
        let qids = Reply::of(&bytes, 111, 1).unwrap().walk().unwrap();
        assert!(qids[0].is_dir() && qids[1].is_symlink());
        assert_eq!((qids[0].path, qids[1].path), (10, 11));
        // More qids than a walk can ask for.
        let bytes = reply(111, 1, &17u16.to_le_bytes());
        assert_eq!(
            Reply::of(&bytes, 111, 1).unwrap().walk().err(),
            Some(Error::Malformed)
        );
    }

    #[test]
    fn a_read_gives_no_more_than_was_asked_and_no_more_than_there_is() {
        let mut body = 3u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"abc");
        let bytes = reply(117, 1, &body);
        assert_eq!(Reply::of(&bytes, 117, 1).unwrap().read(8), Ok(&b"abc"[..]));
        assert_eq!(
            Reply::of(&bytes, 117, 1).unwrap().read(2).err(),
            Some(Error::Malformed)
        );
        // A count larger than the data that came.
        let mut body = 9u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"abc");
        let bytes = reply(117, 1, &body);
        assert_eq!(
            Reply::of(&bytes, 117, 1).unwrap().read(16).err(),
            Some(Error::Malformed)
        );
        let bytes = reply(119, 1, &9u32.to_le_bytes());
        assert_eq!(
            Reply::of(&bytes, 119, 1).unwrap().written(8).err(),
            Some(Error::Malformed)
        );
    }

    fn entry(path: u64, next: u64, kind: u8, name: &[u8]) -> Vec<u8> {
        let mut out = qid_bytes(0, 0, path);
        out.extend_from_slice(&next.to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(name);
        out
    }

    #[test]
    fn a_directory_is_read_whole_or_not_at_all() {
        let mut data = entry(1, 1, 4, b".");
        data.extend_from_slice(&entry(7, 2, 8, b"file"));
        let mut body = (data.len() as u32).to_le_bytes().to_vec();
        body.extend_from_slice(&data);
        let bytes = reply(41, 1, &body);
        let entries = Reply::of(&bytes, 41, 1).unwrap().readdir(4096).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].name, b"file");
        assert_eq!((entries[1].next, entries[1].kind), (2, 8));

        // The last entry cut short.
        let cut = &data[..data.len() - 2];
        let mut body = (cut.len() as u32).to_le_bytes().to_vec();
        body.extend_from_slice(cut);
        let bytes = reply(41, 1, &body);
        assert_eq!(
            Reply::of(&bytes, 41, 1).unwrap().readdir(4096).err(),
            Some(Error::Malformed)
        );

        // Names no directory holds.
        for name in [&b""[..], b"a/b", b"a\0"] {
            let data = entry(1, 1, 8, name);
            let mut body = (data.len() as u32).to_le_bytes().to_vec();
            body.extend_from_slice(&data);
            let bytes = reply(41, 1, &body);
            assert_eq!(
                Reply::of(&bytes, 41, 1).unwrap().readdir(4096).err(),
                Some(Error::Malformed),
                "{name:?}"
            );
        }
    }

    #[test]
    fn attributes_are_read_and_times_do_not_overflow() {
        let mut body = GETATTR_BASIC.to_le_bytes().to_vec();
        body.extend_from_slice(&qid_bytes(0, 3, 42));
        for v in [0o100644u32, 0, 0] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        // nlink, rdev, size, blksize, blocks.
        for v in [1u64, 0, 1234, 4096, 8] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        // atime, mtime, ctime; then what this client does not read.
        for v in [1u64, 5, u64::MAX, u64::MAX, 3, 2_000_000_000, 0, 0, 0, 0] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        let bytes = reply(25, 1, &body);
        let attr = Reply::of(&bytes, 25, 1).unwrap().getattr().unwrap();
        assert_eq!((attr.qid.path, attr.mode, attr.size), (42, 0o100644, 1234));
        assert_eq!(attr.atime, 1_000_000_005);
        assert_eq!(attr.mtime, u64::MAX);
        assert_eq!(attr.ctime, 3_999_999_999);
        // Cut anywhere, it is refused.
        for len in HEADER..HEADER + 8 + 13 + 12 + 40 + 48 {
            let mut cut = bytes[..len].to_vec();
            cut[..4].copy_from_slice(&(len as u32).to_le_bytes());
            assert_eq!(
                Reply::of(&cut, 25, 1).unwrap().getattr().err(),
                Some(Error::Malformed),
                "{len}"
            );
        }
    }
}

//! A reader of TFS, the file system of the C kernel's images and volumes.
//!
//! Written from the format, to move what users have to Burrow: the host
//! tool that converts an image or a volume is its one user
//! (`tools/burrow`). It only reads.
//!
//! The format in short. A file system is a run of 512-byte blocks whose
//! block 0 starts a log: `NVMTFS`, a version, and records. A record is a
//! piece of a serialized tuple, or a link to the run of blocks the log
//! goes on in. Tuples are maps from names to values, and a record either
//! makes one or changes one made before, which it names by the order in
//! which tuples, vectors and names first appeared (the dictionary).
//! Applying every record in order leaves the first tuple of the log as
//! the root: the root directory and, beside its `children`, the settings
//! of the image. A file is a tuple with `extents` (runs of blocks, in
//! blocks) and `filelength` (bytes).
//!
//! Everything here is read from a disk somebody else wrote. No length is
//! believed before it is checked against what is there, nothing recurses
//! on the input, and what the format allows but a reader cannot make
//! sense of is an error, never a guess.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// Bytes in a block: every number of blocks on disk counts these.
pub const BLOCK: u64 = 512;
const MAGIC: &[u8; 6] = b"NVMTFS";
/// Blocks of the first piece of the log.
const FIRST_EXTENSION: u64 = 1;
/// The label's room, with the byte that ends it.
const LABEL_MAX: usize = 32;
/// Blocks in a page of the map of an extent not written whole.
const BLOCKS_PER_PAGE: u64 = 8;

const END_OF_LOG: u8 = 1;
const TUPLE_AVAILABLE: u8 = 2;
const TUPLE_EXTENDED: u8 = 3;
const END_OF_SEGMENT: u8 = 4;
const LOG_EXTENSION_LINK: u8 = 5;

const TYPE_BUFFER: u8 = 0;
const TYPE_TUPLE: u8 = 1;
const TYPE_VECTOR: u8 = 2;
const TYPE_INTEGER: u8 = 3;
const TYPE_STRING: u8 = 4;

/// Where the bytes come from: a file or a partition of one.
pub trait Source {
    /// Fills `buf` from `offset`, or fails: there is no short read.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> core::result::Result<(), Unread>;
    /// Bytes there are.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The source did not give the bytes asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unread;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The source could not be read.
    Io,
    /// No TFS starts here.
    NotTfs,
    /// A version this reader does not know.
    Version(u64),
    /// The log is larger than the caller allows to be held in memory.
    TooLarge,
    /// What is on disk breaks the format; the text says where.
    Corrupt(&'static str),
}

type Result<T> = core::result::Result<T, Error>;

/// A value of a tuple or a vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Tuple(u32),
    Vector(u32),
    Int {
        negative: bool,
        magnitude: u64,
    },
    /// A string, or bytes with no type: old logs do not tell them apart.
    Bytes(Vec<u8>),
    /// There, with nothing in it: how a flag is set.
    Null,
}

/// What the dictionary remembers under a number.
#[derive(Clone, Copy)]
enum Entry {
    Tuple(u32),
    Vector(u32),
    Symbol(u32),
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Cursor { bytes, at: 0 }
    }

    fn left(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn byte(&mut self) -> Result<u8> {
        let b = *self
            .bytes
            .get(self.at)
            .ok_or(Error::Corrupt("the log ends inside a record"))?;
        self.at += 1;
        Ok(b)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        if len > self.left() {
            return Err(Error::Corrupt("a length runs past the end of the log"));
        }
        let out = &self.bytes[self.at..self.at + len];
        self.at += len;
        Ok(out)
    }

    /// Groups of seven bits, the most significant first, into `value`.
    fn more(&mut self, mut value: u64) -> Result<u64> {
        loop {
            let b = self.byte()?;
            if value >> 57 != 0 {
                return Err(Error::Corrupt("a number does not fit 64 bits"));
            }
            value = value << 7 | u64::from(b & 0x7f);
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
    }

    fn varint(&mut self) -> Result<u64> {
        self.more(0)
    }

    /// The header of a value or of a name: whether it is given here or
    /// names an earlier one, its type, and a length or number.
    fn header(&mut self, old: bool) -> Result<(bool, u8, u64)> {
        let b = self.byte()?;
        let imm = b & 0x80 != 0;
        let (kind, ext, len) = if old {
            ((b >> 6) & 1, b & 0x20 != 0, u64::from(b & 0x1f))
        } else {
            ((b >> 4) & 7, b & 0x08 != 0, u64::from(b & 0x07))
        };
        let len = if ext { self.more(len)? } else { len };
        Ok((imm, kind, len))
    }
}

/// The tuples of a log, as its records leave them.
#[derive(Default)]
struct Store {
    tuples: Vec<BTreeMap<u32, Value>>,
    vectors: Vec<Vec<Value>>,
    symbols: Vec<Vec<u8>>,
    by_name: BTreeMap<Vec<u8>, u32>,
    dictionary: Vec<Entry>,
}

/// A tuple or vector whose entries are being read.
enum Frame {
    Tuple { id: u32, left: u64, name: u32 },
    Vector { id: u32, left: u64, at: usize },
}

/// What reading the start of a value gave.
enum Started {
    /// A whole value; `None` is the value that removes an attribute.
    Value(Option<Value>),
    /// A tuple or a vector, whose entries follow.
    Frame(Frame),
}

impl Store {
    fn intern(&mut self, name: &[u8]) -> u32 {
        if let Some(id) = self.by_name.get(name) {
            return *id;
        }
        let id = self.symbols.len() as u32;
        self.symbols.push(name.to_vec());
        self.by_name.insert(name.to_vec(), id);
        id
    }

    fn entry(&self, index: u64) -> Result<Entry> {
        index
            .checked_sub(1)
            .and_then(|i| self.dictionary.get(usize::try_from(i).ok()?))
            .copied()
            .ok_or(Error::Corrupt(
                "a record names something the log never gave",
            ))
    }

    fn start(&mut self, c: &mut Cursor, old: bool) -> Result<Started> {
        let (imm, kind, len) = c.header(old)?;
        // Old logs know two types: tuples and bytes.
        let kind = match (old, kind) {
            (true, 1) => TYPE_TUPLE,
            (true, _) => TYPE_BUFFER,
            (false, kind) => kind,
        };
        match kind {
            TYPE_TUPLE => {
                let id = if imm {
                    let id = self.tuples.len() as u32;
                    self.tuples.push(BTreeMap::new());
                    self.dictionary.push(Entry::Tuple(id));
                    id
                } else {
                    match self.entry(c.varint()?)? {
                        Entry::Tuple(id) => id,
                        _ => return Err(Error::Corrupt("a tuple is named that is not one")),
                    }
                };
                Ok(Started::Frame(Frame::Tuple {
                    id,
                    left: len,
                    name: 0,
                }))
            }
            TYPE_VECTOR => {
                let id = if imm {
                    let id = self.vectors.len() as u32;
                    self.vectors.push(Vec::new());
                    self.dictionary.push(Entry::Vector(id));
                    id
                } else {
                    match self.entry(c.varint()?)? {
                        Entry::Vector(id) => id,
                        _ => return Err(Error::Corrupt("a vector is named that is not one")),
                    }
                };
                Ok(Started::Frame(Frame::Vector {
                    id,
                    left: len,
                    at: 0,
                }))
            }
            TYPE_INTEGER => {
                if !imm {
                    return Err(Error::Corrupt("an integer given by reference"));
                }
                Ok(Started::Value(Some(Value::Int {
                    negative: len != 0,
                    magnitude: c.varint()?,
                })))
            }
            TYPE_STRING | TYPE_BUFFER => {
                if kind == TYPE_BUFFER && len == 0 {
                    return Ok(Started::Value(None));
                }
                if !imm {
                    // The format has the form and no writer ever used
                    // it: what it would name is not bytes.
                    return Err(Error::Corrupt("bytes given by reference"));
                }
                let len = usize::try_from(len)
                    .map_err(|_| Error::Corrupt("a length runs past the end of the log"))?;
                let bytes = c.take(len)?;
                if kind == TYPE_BUFFER && bytes == [0] {
                    return Ok(Started::Value(Some(Value::Null)));
                }
                Ok(Started::Value(Some(Value::Bytes(bytes.to_vec()))))
            }
            _ => Err(Error::Corrupt(
                "a value of a type this reader does not know",
            )),
        }
    }

    /// Applies one record: a tuple, new or changed. Without recursion,
    /// however deep the tuples in it are.
    fn record(&mut self, bytes: &[u8], old: bool) -> Result<()> {
        let mut c = Cursor::new(bytes);
        let mut stack = Vec::new();
        match self.start(&mut c, old)? {
            Started::Frame(frame @ Frame::Tuple { .. }) => stack.push(frame),
            _ => return Err(Error::Corrupt("a record that is not a tuple")),
        }
        // A value read whole, waiting for the frame it belongs to.
        let mut done: Option<Option<Value>> = None;
        while let Some(top) = stack.last_mut() {
            match top {
                Frame::Tuple { id, left, name } => {
                    if let Some(value) = done.take() {
                        let tuple = &mut self.tuples[*id as usize];
                        match value {
                            Some(value) => tuple.insert(*name, value),
                            None => tuple.remove(name),
                        };
                        *left -= 1;
                    }
                    if *left == 0 {
                        done = Some(Some(Value::Tuple(*id)));
                        stack.pop();
                        continue;
                    }
                }
                Frame::Vector { id, left, at } => {
                    if let Some(value) = done.take() {
                        let vector = &mut self.vectors[*id as usize];
                        // An element taken away leaves its place.
                        let value = value.unwrap_or(Value::Null);
                        match vector.get_mut(*at) {
                            Some(slot) => *slot = value,
                            None => vector.push(value),
                        }
                        *at += 1;
                        *left -= 1;
                    }
                    if *left == 0 {
                        done = Some(Some(Value::Vector(*id)));
                        stack.pop();
                        continue;
                    }
                }
            }
            // The next entry of the frame on top: for a tuple, its name
            // first.
            if matches!(stack.last(), Some(Frame::Tuple { .. })) {
                let (imm, _, len) = c.header(old)?;
                let symbol = if imm {
                    let len = usize::try_from(len)
                        .map_err(|_| Error::Corrupt("a length runs past the end of the log"))?;
                    let symbol = self.intern(c.take(len)?);
                    self.dictionary.push(Entry::Symbol(symbol));
                    symbol
                } else {
                    match self.entry(len)? {
                        Entry::Symbol(symbol) => symbol,
                        _ => return Err(Error::Corrupt("a name is named that is not one")),
                    }
                };
                if let Some(Frame::Tuple { name, .. }) = stack.last_mut() {
                    *name = symbol;
                }
            }
            match self.start(&mut c, old)? {
                Started::Value(value) => done = Some(value),
                Started::Frame(frame) => stack.push(frame),
            }
        }
        if c.left() != 0 {
            return Err(Error::Corrupt("a record longer than the tuple in it"));
        }
        Ok(())
    }
}

/// One run of blocks of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extent {
    /// The first block of the file it holds.
    pub file_block: u64,
    /// The first block of the volume it is in.
    pub block: u64,
    /// Blocks of the file it holds.
    pub blocks: u64,
    /// What of it holds data.
    pub state: Written,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    All,
    /// Reserved and never written: it reads as zeros.
    None,
    /// The pages of eight blocks whose bit is set.
    Pages(Vec<u8>),
    /// Its map of pages does not hold: reading it is an error, since
    /// nothing says which of its blocks are the file's.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Directory,
    File,
    Symlink,
    /// The name a Unix socket was bound to: nothing is behind it once
    /// the machine that made it stops.
    Socket,
}

/// A file, directory or link of the volume. Two names of one file are
/// the same `Node`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Node(u32);

/// Names the file system itself gives a meaning; any other attribute
/// of a file is one a program put there.
const OWN: &[&[u8]] = &[
    b"children",
    b"extents",
    b"filelength",
    b"linktarget",
    b"socket",
    b"nlink",
    b"atime",
    b"mtime",
    b"rdev",
    b"..",
    b"special",
    b"special_alloc_size",
    b"handle",
    b"mount",
    b"no_encode",
    b"readonly",
];

pub struct Volume<S> {
    source: S,
    /// Blocks the source has.
    blocks: u64,
    store: Store,
    root: u32,
    pub version: u64,
    pub uuid: [u8; 16],
    pub label: Vec<u8>,
    /// Bytes of log read to open it.
    pub log_bytes: u64,
}

fn number(value: &Value) -> Option<u64> {
    match value {
        Value::Int {
            negative: false,
            magnitude,
        } => Some(*magnitude),
        // Old logs, and the tool that makes images, write numbers as
        // text: the digits it starts with, at least one.
        Value::Bytes(text) => {
            let digits = text.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                return None;
            }
            text[..digits].iter().try_fold(0u64, |n, b| {
                n.checked_mul(10)?.checked_add(u64::from(b - b'0'))
            })
        }
        _ => None,
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| {
        (hash ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

impl<S: Source> Volume<S> {
    /// Whether a TFS starts at the beginning of `source`.
    pub fn probe(source: &S) -> bool {
        let mut magic = [0u8; 6];
        source.read_at(0, &mut magic).is_ok() && &magic == MAGIC
    }

    /// Reads the log of the file system `source` holds and applies it.
    /// `log_limit` bounds the bytes of log held in memory at once and in
    /// all: a log is as long as the history of the volume since it was
    /// last compacted.
    pub fn open(source: S, log_limit: u64) -> Result<Self> {
        let blocks = source.len() / BLOCK;
        let mut store = Store::default();
        let mut seen = BTreeSet::new();
        let (mut start, mut len) = (0u64, FIRST_EXTENSION);
        let mut version = None;
        let mut uuid = [0u8; 16];
        let mut label = Vec::new();
        // A tuple cut over several records: its bytes so far, and how
        // many are to come.
        let mut pending: Vec<u8> = Vec::new();
        let mut owed = 0u64;
        let mut log_bytes = 0u64;
        'log: loop {
            if len == 0 || start.checked_add(len).is_none_or(|end| end > blocks) {
                return Err(if start == 0 {
                    Error::NotTfs
                } else {
                    Error::Corrupt("the log goes on outside the volume")
                });
            }
            if !seen.insert(start) {
                return Err(Error::Corrupt("the log leads back into itself"));
            }
            log_bytes = log_bytes.saturating_add(len * BLOCK);
            if log_bytes > log_limit {
                return Err(Error::TooLarge);
            }
            let mut bytes = vec![0u8; (len * BLOCK) as usize];
            source
                .read_at(start * BLOCK, &mut bytes)
                .map_err(|Unread| Error::Io)?;
            let mut c = Cursor::new(&bytes);
            if c.take(MAGIC.len()).ok() != Some(MAGIC) {
                return Err(if start == 0 {
                    Error::NotTfs
                } else {
                    Error::Corrupt("a piece of the log does not start as one")
                });
            }
            let here = c.varint()?;
            if !(4..=6).contains(&here) {
                return Err(Error::Version(here));
            }
            // Versions 4 and 5 are one format with two ways to write a
            // header, and mix in one log; 6 does not mix with them.
            let old = here == 4;
            let family = here.max(5);
            if *version.get_or_insert(family) != family {
                return Err(Error::Corrupt("pieces of the log of different versions"));
            }
            // The length the piece says of itself: not what it is read
            // by.
            c.varint()?;
            if start == 0 {
                uuid.copy_from_slice(c.take(16)?);
                let rest = &c.bytes[c.at..];
                let end = rest
                    .iter()
                    .take(LABEL_MAX)
                    .position(|b| *b == 0)
                    .ok_or(Error::Corrupt("the label does not end"))?;
                label = c.take(end)?.to_vec();
                c.byte()?;
            }
            loop {
                match c.byte()? {
                    END_OF_LOG => break 'log,
                    END_OF_SEGMENT => {}
                    TUPLE_AVAILABLE => {
                        if owed != 0 {
                            return Err(Error::Corrupt("a tuple starts inside another"));
                        }
                        let (total, segment) = (c.varint()?, c.varint()?);
                        if segment > total || total > log_limit {
                            return Err(Error::Corrupt("a record longer than its tuple"));
                        }
                        let piece = c.take(segment as usize)?;
                        if segment == total {
                            store.record(piece, old)?;
                        } else {
                            pending.clear();
                            pending.extend_from_slice(piece);
                            owed = total - segment;
                        }
                    }
                    TUPLE_EXTENDED => {
                        let segment = c.varint()?;
                        if owed == 0 || segment > owed {
                            return Err(Error::Corrupt("more of a tuple than it has"));
                        }
                        pending.extend_from_slice(c.take(segment as usize)?);
                        owed -= segment;
                        if owed == 0 {
                            store.record(&pending, old)?;
                            pending.clear();
                        }
                    }
                    LOG_EXTENSION_LINK => {
                        start = c.varint()?;
                        len = c.varint()?;
                        continue 'log;
                    }
                    _ => {
                        return Err(Error::Corrupt(
                            "a record of a kind this reader does not know",
                        ));
                    }
                }
            }
        }
        if owed != 0 {
            return Err(Error::Corrupt("the log ends inside a tuple"));
        }
        let root = match store.dictionary.first() {
            Some(Entry::Tuple(id)) => *id,
            _ => return Err(Error::Corrupt("the log holds no root")),
        };
        Ok(Volume {
            source,
            blocks,
            store,
            root,
            version: version.unwrap_or(5),
            uuid,
            label,
            log_bytes,
        })
    }

    /// What the volume is read from.
    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn root(&self) -> Node {
        Node(self.root)
    }

    fn get(&self, node: Node, name: &[u8]) -> Option<&Value> {
        let symbol = self.store.by_name.get(name)?;
        self.store.tuples[node.0 as usize].get(symbol)
    }

    fn tuple(&self, node: Node, name: &[u8]) -> Option<u32> {
        match self.get(node, name) {
            Some(Value::Tuple(id)) => Some(*id),
            _ => None,
        }
    }

    pub fn kind(&self, node: Node) -> Kind {
        // In the order the C kernel decides it: what has extents is a
        // file whatever else it has.
        if self.tuple(node, b"extents").is_some() {
            Kind::File
        } else if self.tuple(node, b"children").is_some() {
            Kind::Directory
        } else if matches!(self.get(node, b"linktarget"), Some(Value::Bytes(_))) {
            Kind::Symlink
        } else if self.get(node, b"socket").is_some() {
            Kind::Socket
        } else {
            Kind::File
        }
    }

    /// The entries of a directory, by name. What is not a file,
    /// directory or link (the C kernel ignores it too) is left out.
    pub fn children(&self, dir: Node) -> Vec<(&[u8], Node)> {
        let Some(children) = self.tuple(dir, b"children") else {
            return Vec::new();
        };
        let mut out: Vec<(&[u8], Node)> = self.store.tuples[children as usize]
            .iter()
            .filter_map(|(symbol, value)| match value {
                Value::Tuple(id) => Some((&self.store.symbols[*symbol as usize][..], Node(*id))),
                _ => None,
            })
            .collect();
        out.sort_unstable();
        out
    }

    /// Bytes in a file.
    pub fn size(&self, file: Node) -> u64 {
        self.get(file, b"filelength").and_then(number).unwrap_or(0)
    }

    /// Whether the file is marked as one nobody may write: the C
    /// kernel marks the program it runs.
    pub fn read_only(&self, file: Node) -> bool {
        self.get(file, b"readonly").is_some()
    }

    pub fn link_target(&self, link: Node) -> Option<&[u8]> {
        match self.get(link, b"linktarget") {
            Some(Value::Bytes(target)) => Some(target),
            _ => None,
        }
    }

    /// `(access, change)` in nanoseconds since 1970, where the volume
    /// has them: it keeps seconds with 32 bits of fraction.
    pub fn times(&self, node: Node) -> (Option<u64>, Option<u64>) {
        let ns = |name: &[u8]| {
            let fixed = self.get(node, name).and_then(number)?;
            let fraction = ((fixed & 0xffff_ffff) * 1_000_000_000) >> 32;
            (fixed >> 32)
                .checked_mul(1_000_000_000)?
                .checked_add(fraction)
        };
        (ns(b"atime"), ns(b"mtime"))
    }

    /// Attributes of a file the file system gives no meaning: the
    /// extended attributes programs set. Of the root, the settings of
    /// the image.
    pub fn others(&self, node: Node) -> Vec<(&[u8], &Value)> {
        let mut out: Vec<(&[u8], &Value)> = self.store.tuples[node.0 as usize]
            .iter()
            .map(|(symbol, value)| (&self.store.symbols[*symbol as usize][..], value))
            .filter(|(name, _)| !OWN.contains(name))
            .collect();
        out.sort_unstable_by_key(|(name, _)| *name);
        out
    }

    /// The entries of a tuple that is a value, by name.
    pub fn entries(&self, tuple: u32) -> Vec<(&[u8], &Value)> {
        let mut out: Vec<(&[u8], &Value)> = self
            .store
            .tuples
            .get(tuple as usize)
            .into_iter()
            .flatten()
            .map(|(symbol, value)| (&self.store.symbols[*symbol as usize][..], value))
            .collect();
        out.sort_unstable_by_key(|(name, _)| *name);
        out
    }

    /// The elements of a vector that is a value.
    pub fn elements(&self, vector: u32) -> &[Value] {
        self.store
            .vectors
            .get(vector as usize)
            .map_or(&[], |v| &v[..])
    }

    /// The runs of blocks of a file, in the order of the file, checked:
    /// inside the volume and not over one another.
    pub fn extents(&self, file: Node) -> Result<Vec<Extent>> {
        let Some(extents) = self.tuple(file, b"extents") else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (key, value) in &self.store.tuples[extents as usize] {
            let Value::Tuple(id) = value else {
                return Err(Error::Corrupt("an extent that is not a tuple"));
            };
            let extent = Node(*id);
            let field = |name: &[u8]| {
                self.get(extent, name)
                    .and_then(number)
                    .ok_or(Error::Corrupt("an extent lacks a number it must have"))
            };
            let file_block = number(&Value::Bytes(self.store.symbols[*key as usize].clone()))
                .ok_or(Error::Corrupt("an extent at no place in its file"))?;
            let (block, blocks) = (field(b"offset")?, field(b"length")?);
            field(b"allocated")?;
            if block
                .checked_add(blocks)
                .is_none_or(|end| end > self.blocks)
                || file_block.checked_add(blocks).is_none()
            {
                return Err(Error::Corrupt("an extent outside the volume"));
            }
            let state = if self.get(extent, b"uninited").is_none() {
                Written::All
            } else {
                match self.get(extent, b"idesc") {
                    None => Written::None,
                    Some(Value::Bytes(map)) => page_map(map, block, blocks),
                    Some(_) => Written::Unknown,
                }
            };
            if blocks != 0 {
                out.push(Extent {
                    file_block,
                    block,
                    blocks,
                    state,
                });
            }
        }
        out.sort_unstable_by_key(|e| e.file_block);
        if out
            .windows(2)
            .any(|pair| pair[0].file_block + pair[0].blocks > pair[1].file_block)
        {
            return Err(Error::Corrupt("two extents hold the same part of a file"));
        }
        Ok(out)
    }

    /// Reads bytes of one extent: `buf` from `offset` bytes into it.
    /// What the extent never had written reads as zeros.
    pub fn read_extent(&self, extent: &Extent, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > extent.blocks * BLOCK)
        {
            return Err(Error::Corrupt("a read outside an extent"));
        }
        let at = extent.block * BLOCK + offset;
        match &extent.state {
            Written::All => self.source.read_at(at, buf).map_err(|Unread| Error::Io),
            Written::None => {
                buf.fill(0);
                Ok(())
            }
            Written::Unknown => Err(Error::Corrupt(
                "an extent whose map of written pages does not hold",
            )),
            Written::Pages(bits) => {
                let page = BLOCKS_PER_PAGE * BLOCK;
                let mut done = 0;
                while done < buf.len() {
                    let pos = offset + done as u64;
                    let index = (pos / page) as usize;
                    let len = ((page - pos % page) as usize).min(buf.len() - done);
                    let piece = &mut buf[done..done + len];
                    if bits
                        .get(index / 8)
                        .is_some_and(|b| b >> (index % 8) & 1 != 0)
                    {
                        self.source
                            .read_at(at + done as u64, piece)
                            .map_err(|Unread| Error::Io)?;
                    } else {
                        piece.fill(0);
                    }
                    done += len;
                }
                Ok(())
            }
        }
    }

    /// The settings of the image as the C tools write a manifest: the
    /// root without its files.
    pub fn manifest(&self) -> String {
        let mut out = String::new();
        // What is being written: a value, or the closing of a tuple or
        // vector. A tuple met inside itself is written empty.
        enum Step<'a> {
            Value(&'a Value),
            Text(&'static str),
            Name(&'a [u8]),
            Leave(u32),
        }
        let mut open = BTreeSet::new();
        let mut steps = vec![Step::Text(")")];
        for (name, value) in self.others(self.root()).into_iter().rev() {
            steps.push(Step::Value(value));
            steps.push(Step::Name(name));
        }
        out.push('(');
        while let Some(step) = steps.pop() {
            match step {
                Step::Text(text) => out.push_str(text),
                Step::Leave(id) => {
                    open.remove(&id);
                    out.push(')');
                }
                Step::Name(name) => {
                    if !out.ends_with('(') && !out.ends_with('[') {
                        out.push(' ');
                    }
                    text(&mut out, name);
                    out.push(':');
                }
                Step::Value(Value::Null) => {}
                Step::Value(Value::Int {
                    negative,
                    magnitude,
                }) => {
                    if *negative {
                        out.push('-');
                    }
                    out.push_str(&alloc::format!("{magnitude}"));
                }
                Step::Value(Value::Bytes(bytes)) => text(&mut out, bytes),
                Step::Value(Value::Tuple(id)) => {
                    out.push('(');
                    if !open.insert(*id) {
                        out.push(')');
                        continue;
                    }
                    steps.push(Step::Leave(*id));
                    for (name, value) in self.entries(*id).into_iter().rev() {
                        steps.push(Step::Value(value));
                        steps.push(Step::Name(name));
                    }
                }
                Step::Value(Value::Vector(id)) => {
                    out.push('[');
                    steps.push(Step::Text("]"));
                    let elements = self.elements(*id);
                    for (i, value) in elements.iter().enumerate().rev() {
                        steps.push(Step::Value(value));
                        if i != 0 {
                            steps.push(Step::Text(" "));
                        }
                    }
                }
            }
        }
        out
    }
}

/// A name or a string of a manifest: as it is when that reads back, in
/// quotes otherwise.
fn text(out: &mut String, bytes: &[u8]) {
    let plain = !bytes.is_empty()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./=+@,%".contains(b));
    if plain {
        out.extend(bytes.iter().map(|b| *b as char));
        return;
    }
    out.push('"');
    for b in bytes {
        match b {
            b'"' | b'\\' => {
                out.push('\\');
                out.push(*b as char);
            }
            0x20..=0x7e => out.push(*b as char),
            _ => out.push_str(&alloc::format!("\\x{b:02x}")),
        }
    }
    out.push('"');
}

/// The map of the pages of an extent that were written: `ID6\0`, how
/// many pages, the block it is the map of, a bit a page, and a sum of
/// all that. One that does not hold makes the extent unreadable, as the
/// C kernel has it: nothing else says which blocks are the file's.
fn page_map(map: &[u8], block: u64, blocks: u64) -> Written {
    let word = |at: usize, len: usize| {
        let mut raw = [0u8; 8];
        raw[..len].copy_from_slice(&map[at..at + len]);
        u64::from_le_bytes(raw)
    };
    if map.len() < 24 {
        return Written::Unknown;
    }
    let pages = word(4, 4);
    let bits = pages.div_ceil(8) as usize;
    if map.len() != 16 + bits + 8
        || &map[..4] != b"ID6\0"
        || word(8, 8) != block
        || pages < blocks.div_ceil(BLOCKS_PER_PAGE)
        || word(16 + bits, 8) != fnv1a(&map[..16 + bits])
    {
        return Written::Unknown;
    }
    Written::Pages(map[16..16 + bits].to_vec())
}

/// Bytes of an image: `(start, length)`.
pub type Range = (u64, u64);

/// Where the file systems of an image are: `(boot, root)` as byte
/// ranges `(start, length)`, from the partition table in its first
/// block. `None` for what the image does not have; a volume, which has
/// no table, is `(None, None)` and starts at byte 0.
pub fn partitions(first_block: &[u8; 512], image_len: u64) -> (Option<Range>, Option<Range>) {
    if first_block[510..] != [0x55, 0xaa] {
        return (None, None);
    }
    let entry = |slot: usize| {
        let e = &first_block[0x1be + slot * 16..0x1be + slot * 16 + 16];
        let word =
            |at: usize| u64::from(u32::from_le_bytes([e[at], e[at + 1], e[at + 2], e[at + 3]]));
        (e[4], word(8) * BLOCK, word(12) * BLOCK)
    };
    // With a partition for UEFI in front, the others come one later.
    let first = usize::from(entry(0).0 == 0xef);
    let part = |slot: usize, to_end: bool| {
        let (_, start, len) = entry(slot);
        if start == 0 || start >= image_len {
            return None;
        }
        // The root goes to the end of the image whatever its entry
        // says, as the C kernel reads it.
        let len = if to_end {
            image_len - start
        } else {
            len.min(image_len - start)
        };
        (len != 0).then_some((start, len))
    };
    (part(first, false), part(first + 1, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mem(Vec<u8>);
    impl Source for Mem {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> core::result::Result<(), Unread> {
            let start = usize::try_from(offset).map_err(|_| Unread)?;
            let end = start.checked_add(buf.len()).ok_or(Unread)?;
            buf.copy_from_slice(self.0.get(start..end).ok_or(Unread)?);
            Ok(())
        }
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
    }

    /// A volume of `blocks` blocks whose log, after the first block,
    /// is `records` in one piece of 8 blocks at block 1.
    fn volume(records: &[u8], blocks: usize) -> Vec<u8> {
        let mut image = vec![0u8; blocks * 512];
        let mut head = b"NVMTFS\x06\x01".to_vec();
        head.extend_from_slice(&[0x11; 16]);
        head.extend_from_slice(b"data\0");
        head.extend_from_slice(&[LOG_EXTENSION_LINK, 1, 8, END_OF_LOG]);
        image[..head.len()].copy_from_slice(&head);
        let mut second = b"NVMTFS\x06\x08".to_vec();
        second.extend_from_slice(records);
        second.push(END_OF_LOG);
        image[512..512 + second.len()].copy_from_slice(&second);
        image
    }

    fn record(tuple: &[u8]) -> Vec<u8> {
        let mut out = vec![TUPLE_AVAILABLE, tuple.len() as u8, tuple.len() as u8];
        out.extend_from_slice(tuple);
        out
    }

    /// The log of a volume with one file `a` of five bytes at block 16,
    /// as the tool that makes images writes it.
    fn one_file() -> Vec<u8> {
        let mut log = Vec::new();
        // root [1] = (children [2]: ([3] a [4]: () [5]))
        log.extend(record(b"\x91\x88\x08children\x91\x81a\x90"));
        // [5].extents [6] = () [7]
        log.extend(record(b"\x11\x05\x88\x07extents\x90"));
        // [7]."0" [8] = (offset: 16, length: 1, allocated: 1, uninited) [9..13]
        log.extend(record(
            b"\x11\x07\x810\x94\x86offset\xb0\x10\x86length\xb0\x01\x88\x09allocated\xb0\x01\x88\x08uninited\x81\x00",
        ));
        // [9].uninited removed
        log.extend(record(b"\x11\x09\x08\x0d\x80"));
        // [5].filelength [14] = 5
        log.extend(record(b"\x11\x05\x88\x0afilelength\xb0\x05"));
        log
    }

    #[test]
    fn a_file_is_found_and_read() {
        let mut image = volume(&one_file(), 32);
        image[16 * 512..16 * 512 + 5].copy_from_slice(b"hello");
        let vol = Volume::open(Mem(image), 1 << 20).unwrap();
        assert_eq!(
            (vol.version, &vol.label[..], vol.uuid),
            (6, &b"data"[..], [0x11; 16])
        );
        let children = vol.children(vol.root());
        assert_eq!(children.len(), 1);
        let (name, file) = children[0];
        assert_eq!(
            (name, vol.kind(file), vol.size(file)),
            (&b"a"[..], Kind::File, 5)
        );
        let extents = vol.extents(file).unwrap();
        assert_eq!(
            extents,
            [Extent {
                file_block: 0,
                block: 16,
                blocks: 1,
                state: Written::All
            }]
        );
        let mut buf = [0u8; 5];
        vol.read_extent(&extents[0], 0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        assert_eq!(vol.manifest(), "()");
    }

    #[test]
    fn later_records_change_and_remove() {
        let mut log = one_file();
        // children [3].b [15] = (linktarget [16]: "a")
        log.extend(record(b"\x11\x03\x81b\x91\x88\x0alinktarget\xc1a"));
        // children [3].a removed; root.program [18] = "/b"
        log.extend(record(b"\x11\x03\x04\x80"));
        log.extend(record(b"\x11\x01\x87program\xc2/b"));
        let vol = Volume::open(Mem(volume(&log, 32)), 1 << 20).unwrap();
        let children = vol.children(vol.root());
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].0, b"b");
        assert_eq!(vol.kind(children[0].1), Kind::Symlink);
        assert_eq!(vol.link_target(children[0].1), Some(&b"a"[..]));
        assert_eq!(vol.manifest(), "(program:/b)");
    }

    #[test]
    fn a_tuple_cut_over_two_pieces_of_the_log() {
        let tuple = b"\x91\x88\x08children\x91\x81a\x90";
        let mut image = vec![0u8; 64 * 512];
        let mut head = b"NVMTFS\x06\x01".to_vec();
        head.extend_from_slice(&[0; 16]);
        head.extend_from_slice(&[0, LOG_EXTENSION_LINK, 1, 1, END_OF_LOG]);
        image[..head.len()].copy_from_slice(&head);
        let mut second = b"NVMTFS\x06\x01".to_vec();
        second.extend_from_slice(&[TUPLE_AVAILABLE, tuple.len() as u8, 4]);
        second.extend_from_slice(&tuple[..4]);
        second.extend_from_slice(&[LOG_EXTENSION_LINK, 9, 2, END_OF_LOG]);
        image[512..512 + second.len()].copy_from_slice(&second);
        let mut third = b"NVMTFS\x06\x02".to_vec();
        third.extend_from_slice(&[TUPLE_EXTENDED, tuple.len() as u8 - 4]);
        third.extend_from_slice(&tuple[4..]);
        third.extend_from_slice(&[END_OF_SEGMENT, END_OF_LOG]);
        image[9 * 512..9 * 512 + third.len()].copy_from_slice(&third);
        let vol = Volume::open(Mem(image), 1 << 20).unwrap();
        assert_eq!(vol.children(vol.root())[0].0, b"a");
        assert_eq!(vol.log_bytes, 4 * 512);
    }

    #[test]
    fn the_old_way_to_write_a_header() {
        // Version 4: type in one bit, numbers as text.
        let mut image = vec![0u8; 32 * 512];
        let mut head = b"NVMTFS\x04\x01".to_vec();
        head.extend_from_slice(&[0; 16]);
        head.push(0);
        // (children: (a: (filelength: "12")))
        head.extend(record(
            b"\xc1\xa0\x08children\xc1\x81a\xc1\xa0\x0afilelength\x8212",
        ));
        head.push(END_OF_LOG);
        image[..head.len()].copy_from_slice(&head);
        let vol = Volume::open(Mem(image), 1 << 20).unwrap();
        let (_, file) = vol.children(vol.root())[0];
        assert_eq!((vol.version, vol.size(file)), (5, 12));
    }

    #[test]
    fn what_breaks_the_format_is_refused() {
        let open = |image: Vec<u8>| Volume::open(Mem(image), 1 << 20).err();
        assert_eq!(open(vec![0u8; 4096]), Some(Error::NotTfs));
        assert_eq!(open(Vec::new()), Some(Error::NotTfs));
        let good = volume(&one_file(), 32);
        // A version from the future.
        let mut image = good.clone();
        image[6] = 7;
        assert_eq!(open(image), Some(Error::Version(7)));
        // A link outside the volume, and one back to the start.
        let mut image = good.clone();
        image[8 + 16 + 5 + 2] = 64;
        assert!(matches!(open(image), Some(Error::Corrupt(_))));
        let mut image = good.clone();
        image[512 + 8] = LOG_EXTENSION_LINK;
        image[512 + 9] = 1;
        image[512 + 10] = 8;
        assert_eq!(
            open(image),
            Some(Error::Corrupt("the log leads back into itself"))
        );
        // No end: the piece runs out.
        let mut image = good.clone();
        let end = 512 + 8 + one_file().len();
        image[end] = END_OF_SEGMENT;
        for b in &mut image[end + 1..9 * 512] {
            *b = END_OF_SEGMENT;
        }
        assert!(matches!(open(image), Some(Error::Corrupt(_))));
        // A record that names what was never given.
        let log = record(b"\x11\x63\x81a\x90");
        assert!(matches!(open(volume(&log, 32)), Some(Error::Corrupt(_))));
        // A record with bytes after its tuple.
        let log = record(b"\x90\x00");
        assert!(matches!(open(volume(&log, 32)), Some(Error::Corrupt(_))));
        // More log than the caller allows.
        assert_eq!(Volume::open(Mem(good), 1024).err(), Some(Error::TooLarge));
    }

    #[test]
    fn extents_are_checked() {
        // An extent past the end of a volume of 32 blocks.
        let mut log = one_file();
        log.extend(record(b"\x11\x09\x08\x0a\xb0\x40"));
        let vol = Volume::open(Mem(volume(&log, 32)), 1 << 20).unwrap();
        let (_, file) = vol.children(vol.root())[0];
        assert_eq!(
            vol.extents(file),
            Err(Error::Corrupt("an extent outside the volume"))
        );
        // Two extents over the same block of the file.
        let mut log = one_file();
        log.extend(record(b"\x11\x09\x08\x0b\xb0\x02"));
        log.extend(record(
            b"\x11\x07\x811\x93\x08\x0a\xb0\x14\x08\x0b\xb0\x01\x08\x0c\xb0\x01",
        ));
        let vol = Volume::open(Mem(volume(&log, 32)), 1 << 20).unwrap();
        let (_, file) = vol.children(vol.root())[0];
        assert_eq!(
            vol.extents(file),
            Err(Error::Corrupt("two extents hold the same part of a file"))
        );
    }

    #[test]
    fn an_extent_written_in_part() {
        let block = 16u64;
        let mut map = b"ID6\0".to_vec();
        map.extend_from_slice(&2u32.to_le_bytes());
        map.extend_from_slice(&block.to_le_bytes());
        map.push(0b10);
        let sum = fnv1a(&map);
        map.extend_from_slice(&sum.to_le_bytes());
        assert_eq!(page_map(&map, block, 16), Written::Pages(vec![0b10]));
        // For another block, too short for the extent, or changed.
        assert_eq!(page_map(&map, block + 1, 16), Written::Unknown);
        assert_eq!(page_map(&map, block, 17), Written::Unknown);
        let mut bad = map.clone();
        bad[16] = 0b11;
        assert_eq!(page_map(&bad, block, 16), Written::Unknown);
        assert_eq!(page_map(&map[..20], block, 16), Written::Unknown);

        let mut image = volume(&one_file(), 64);
        image[16 * 512..32 * 512].fill(0xaa);
        let vol = Volume::open(Mem(image), 1 << 20).unwrap();
        let extent = Extent {
            file_block: 0,
            block,
            blocks: 16,
            state: Written::Pages(vec![0b10]),
        };
        let mut buf = vec![1u8; 16 * 512 - 100];
        vol.read_extent(&extent, 50, &mut buf).unwrap();
        // The first page was never written; the second was.
        assert!(buf[..4096 - 50].iter().all(|b| *b == 0));
        assert!(buf[4096 - 50..].iter().all(|b| *b == 0xaa));
        assert!(vol.read_extent(&extent, 16 * 512, &mut [0]).is_err());
    }

    #[test]
    fn times_are_seconds_with_a_fraction() {
        let mut log = one_file();
        // [5].mtime = 1_600_000_000.5 s as 32.32
        let fixed: u64 = (1_600_000_000 << 32) | 0x8000_0000;
        let mut tuple = b"\x11\x05\x85mtime\xb0".to_vec();
        let mut groups = Vec::new();
        let mut n = fixed;
        loop {
            groups.push((n & 0x7f) as u8);
            n >>= 7;
            if n == 0 {
                break;
            }
        }
        for (i, g) in groups.iter().enumerate().rev() {
            tuple.push(if i == 0 { *g } else { g | 0x80 });
        }
        log.extend(record(&tuple));
        let vol = Volume::open(Mem(volume(&log, 32)), 1 << 20).unwrap();
        let (_, file) = vol.children(vol.root())[0];
        assert_eq!(vol.times(file), (None, Some(1_600_000_000_500_000_000)));
    }

    #[test]
    fn the_table_of_an_image() {
        let mut first = [0u8; 512];
        assert_eq!(partitions(&first, 1 << 20), (None, None));
        first[510] = 0x55;
        first[511] = 0xaa;
        // The compact layout: an empty boot slot and the root at block 9.
        first[0x1be + 8] = 9;
        first[0x1ce + 4] = 0x83;
        first[0x1ce + 8] = 9;
        first[0x1ce + 12] = 1;
        assert_eq!(
            partitions(&first, 1 << 20),
            (None, Some((4608, (1 << 20) - 4608)))
        );
        // With a UEFI partition first, boot and root are the next two.
        let mut first = [0u8; 512];
        first[510] = 0x55;
        first[511] = 0xaa;
        first[0x1be + 4] = 0xef;
        first[0x1be + 8] = 1;
        first[0x1ce + 8] = 16;
        first[0x1ce + 12] = 8;
        first[0x1de + 8] = 32;
        assert_eq!(
            partitions(&first, 1 << 20),
            (
                Some((16 * 512, 8 * 512)),
                Some((32 * 512, (1 << 20) - 32 * 512))
            )
        );
    }
}

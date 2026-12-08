//! Flattened device tree reader.
//!
//! The device tree is the first thing the kernel reads on ARM64 and it comes
//! from outside, so every offset is checked against the blob before use and
//! nothing here allocates: the reader runs before there is a heap.

/// Why a blob was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdtError {
    /// Shorter than its own header says, or than a header at all.
    Truncated,
    /// The magic number is not `0xd00dfeed`.
    BadMagic,
    /// A version this reader does not understand (needs `last_comp_version <= 17`).
    BadVersion,
    /// A block offset or size points outside the blob.
    BadLayout,
    /// The structure block has an unknown token or ends inside a node.
    BadStructure,
}

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;
const END: u32 = 9;
/// Deeper trees than this are rejected rather than walked without bound.
pub const MAX_DEPTH: usize = 16;

fn be32(data: &[u8], off: usize) -> Option<u32> {
    let b = data.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn be64(data: &[u8], off: usize) -> Option<u64> {
    Some((u64::from(be32(data, off)?) << 32) | u64::from(be32(data, off.checked_add(4)?)?))
}

/// Size a blob claims in its header, so a caller holding only a pointer can
/// decide how many bytes to hand to [`Fdt::new`]. `header` needs 8 bytes.
pub fn total_size(header: &[u8]) -> Result<usize, FdtError> {
    if be32(header, 0).ok_or(FdtError::Truncated)? != MAGIC {
        return Err(FdtError::BadMagic);
    }
    Ok(be32(header, 4).ok_or(FdtError::Truncated)? as usize)
}

/// A validated device tree blob.
#[derive(Clone, Copy)]
pub struct Fdt<'a> {
    structure: &'a [u8],
    strings: &'a [u8],
    reservations: &'a [u8],
    size: usize,
}

impl<'a> Fdt<'a> {
    /// Checks the header and block bounds of `data`. The structure block is
    /// validated lazily: every accessor stops at the first malformed token.
    pub fn new(data: &'a [u8]) -> Result<Self, FdtError> {
        let size = total_size(data)?;
        if size < 40 || size > data.len() {
            return Err(FdtError::Truncated);
        }
        let data = &data[..size];
        let field = |i: usize| {
            be32(data, i * 4)
                .map(|v| v as usize)
                .ok_or(FdtError::Truncated)
        };
        let (off_struct, off_strings, off_rsv) = (field(2)?, field(3)?, field(4)?);
        let last_comp = field(6)?;
        let (size_strings, size_struct) = (field(8)?, field(9)?);
        if last_comp > 17 || field(5)? < 16 {
            return Err(FdtError::BadVersion);
        }
        let block = |off: usize, len: usize| {
            off.checked_add(len)
                .and_then(|end| data.get(off..end))
                .ok_or(FdtError::BadLayout)
        };
        let structure = block(off_struct, size_struct)?;
        if off_struct % 4 != 0 || size_struct % 4 != 0 {
            return Err(FdtError::BadLayout);
        }
        Ok(Self {
            structure,
            strings: block(off_strings, size_strings)?,
            reservations: data.get(off_rsv..).ok_or(FdtError::BadLayout)?,
            size,
        })
    }

    /// Bytes the blob occupies, from its header.
    pub fn size(&self) -> usize {
        self.size
    }

    /// The `(address, size)` pairs of the memory reservation block.
    pub fn reservations(&self) -> impl Iterator<Item = (u64, u64)> + use<'a> {
        let data = self.reservations;
        (0..).map_while(move |i| {
            let (addr, size) = (be64(data, i * 16)?, be64(data, i * 16 + 8)?);
            (addr != 0 || size != 0).then_some((addr, size))
        })
    }

    /// The root node, or `None` when the structure block does not start with one.
    pub fn root(&self) -> Option<Node<'a>> {
        let mut off = 0;
        loop {
            match be32(self.structure, off)? {
                NOP => off += 4,
                BEGIN_NODE => return Node::at(*self, off),
                _ => return None,
            }
        }
    }

    /// The node at an absolute path such as `/chosen`. Unit addresses may be
    /// left out (`/cpus/cpu` finds `cpu@0`).
    pub fn find(&self, path: &str) -> Option<Node<'a>> {
        let mut node = self.root()?;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            node = node
                .children()
                .find(|c| c.name() == part || c.base_name() == part)?;
        }
        Some(node)
    }

    /// Calls `f` for every node, parents first, with the `#address-cells` and
    /// `#size-cells` that apply to the node's own `reg`. Stops when `f`
    /// returns `Some` and returns that value.
    pub fn visit<T>(&self, mut f: impl FnMut(&Node<'a>, Cells) -> Option<T>) -> Option<T> {
        fn go<'a, T>(
            node: &Node<'a>,
            cells: Cells,
            depth: usize,
            f: &mut impl FnMut(&Node<'a>, Cells) -> Option<T>,
        ) -> Option<T> {
            if let Some(v) = f(node, cells) {
                return Some(v);
            }
            if depth >= MAX_DEPTH {
                return None;
            }
            let inner = node.child_cells();
            node.children().find_map(|c| go(&c, inner, depth + 1, f))
        }
        go(&self.root()?, Cells::DEFAULT, 0, &mut f)
    }

    /// The first node whose `compatible` list contains `compat`.
    pub fn find_compatible(&self, compat: &str) -> Option<(Node<'a>, Cells)> {
        self.visit(|n, cells| n.is_compatible(compat).then_some((*n, cells)))
    }

    fn string(&self, off: usize) -> Option<&'a str> {
        let rest = self.strings.get(off..)?;
        let len = rest.iter().position(|&b| b == 0)?;
        core::str::from_utf8(&rest[..len]).ok()
    }
}

/// How many 32-bit cells an address and a size take in a `reg` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cells {
    pub address: u32,
    pub size: u32,
}

impl Cells {
    /// What the specification says applies when a parent declares nothing.
    pub const DEFAULT: Cells = Cells {
        address: 2,
        size: 1,
    };
}

/// One node of the tree.
#[derive(Clone, Copy)]
pub struct Node<'a> {
    fdt: Fdt<'a>,
    name: &'a str,
    /// Offset in the structure block of the first token after the name.
    body: usize,
}

enum Token<'a> {
    Prop {
        name: &'a str,
        value: &'a [u8],
        next: usize,
    },
    Child {
        node: Node<'a>,
    },
    End,
}

impl<'a> Node<'a> {
    fn at(fdt: Fdt<'a>, off: usize) -> Option<Self> {
        let rest = fdt.structure.get(off + 4..)?;
        let len = rest.iter().position(|&b| b == 0)?;
        let name = core::str::from_utf8(&rest[..len]).ok()?;
        Some(Self {
            fdt,
            name,
            body: off + 4 + ((len + 1 + 3) & !3),
        })
    }

    /// Reads the token at `off`, skipping NOPs.
    fn token(&self, mut off: usize) -> Option<Token<'a>> {
        let s = self.fdt.structure;
        loop {
            match be32(s, off)? {
                NOP => off += 4,
                PROP => {
                    let len = be32(s, off + 4)? as usize;
                    let name = self.fdt.string(be32(s, off + 8)? as usize)?;
                    let start = off + 12;
                    let value = s.get(start..start.checked_add(len)?)?;
                    let next = start + ((len + 3) & !3);
                    return Some(Token::Prop { name, value, next });
                }
                BEGIN_NODE => {
                    return Some(Token::Child {
                        node: Node::at(self.fdt, off)?,
                    });
                }
                END_NODE | END => return Some(Token::End),
                _ => return None,
            }
        }
    }

    /// Offset just past this node's `END_NODE`, or `None` if it is malformed.
    fn end(&self, depth: usize) -> Option<usize> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut off = self.body;
        loop {
            match self.token(off)? {
                Token::Prop { next, .. } => off = next,
                Token::Child { node } => off = node.end(depth + 1)?,
                Token::End => {
                    // `token` skipped NOPs: find the END_NODE it stopped at.
                    while be32(self.fdt.structure, off)? == NOP {
                        off += 4;
                    }
                    return (be32(self.fdt.structure, off)? == END_NODE).then_some(off + 4);
                }
            }
        }
    }

    /// Full node name, with its unit address (`cpu@0`). Empty for the root.
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// Node name without the unit address (`cpu`).
    pub fn base_name(&self) -> &'a str {
        self.name.split('@').next().unwrap_or(self.name)
    }

    /// The properties of this node, in blob order.
    pub fn props(&self) -> impl Iterator<Item = (&'a str, &'a [u8])> + use<'a> {
        let (node, mut off) = (*self, self.body);
        core::iter::from_fn(move || match node.token(off)? {
            Token::Prop { name, value, next } => {
                off = next;
                Some((name, value))
            }
            _ => None,
        })
    }

    /// The direct children of this node.
    pub fn children(&self) -> impl Iterator<Item = Node<'a>> + use<'a> {
        let node = *self;
        // Properties come before children in a well-formed blob.
        let mut off = Some(self.body);
        core::iter::from_fn(move || {
            loop {
                match node.token(off?)? {
                    Token::Prop { next, .. } => off = Some(next),
                    Token::Child { node: child } => {
                        off = child.end(0);
                        return Some(child);
                    }
                    Token::End => return None,
                }
            }
        })
    }

    /// The raw value of a property.
    pub fn prop(&self, name: &str) -> Option<&'a [u8]> {
        self.props().find(|(n, _)| *n == name).map(|(_, v)| v)
    }

    /// A property holding one big-endian `u32`.
    pub fn prop_u32(&self, name: &str) -> Option<u32> {
        let v = self.prop(name)?;
        (v.len() == 4).then(|| be32(v, 0)).flatten()
    }

    /// A property holding one address: 4 or 8 bytes, big-endian.
    pub fn prop_u64(&self, name: &str) -> Option<u64> {
        let v = self.prop(name)?;
        match v.len() {
            4 => be32(v, 0).map(u64::from),
            8 => be64(v, 0),
            _ => None,
        }
    }

    /// A property holding one NUL-terminated string.
    pub fn prop_str(&self, name: &str) -> Option<&'a str> {
        let v = self.prop(name)?;
        let len = v.iter().position(|&b| b == 0)?;
        core::str::from_utf8(&v[..len]).ok()
    }

    /// Whether the `compatible` string list contains `compat`.
    pub fn is_compatible(&self, compat: &str) -> bool {
        self.prop("compatible")
            .is_some_and(|v| v.split(|&b| b == 0).any(|s| s == compat.as_bytes()))
    }

    /// The cell sizes this node declares for its children's `reg`.
    pub fn child_cells(&self) -> Cells {
        Cells {
            address: self
                .prop_u32("#address-cells")
                .unwrap_or(Cells::DEFAULT.address),
            size: self.prop_u32("#size-cells").unwrap_or(Cells::DEFAULT.size),
        }
    }

    /// Decodes `reg` as `(address, size)` pairs using the parent's `cells`.
    /// Cell counts above 2 are not addresses this kernel can use and yield nothing.
    pub fn reg(&self, cells: Cells) -> impl Iterator<Item = (u64, u64)> + use<'a> {
        let data = self.prop("reg").unwrap_or(&[]);
        let (ac, sc) = (cells.address as usize, cells.size as usize);
        let ok = (1..=2).contains(&ac) && sc <= 2;
        let step = (ac + sc) * 4;
        (0..).map_while(move |i| {
            if !ok {
                return None;
            }
            let off = i * step;
            Some((
                read_cells(data, off, ac)?,
                read_cells(data, off + ac * 4, sc)?,
            ))
        })
    }
}

/// Reads `cells` (0, 1 or 2) big-endian 32-bit cells as one number.
pub fn read_cells(data: &[u8], off: usize, cells: usize) -> Option<u64> {
    match cells {
        0 => Some(0),
        1 => be32(data, off).map(u64::from),
        2 => be64(data, off),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// Builds blobs for the tests, so they do not depend on `dtc`.
    #[derive(Default)]
    struct Builder {
        structure: Vec<u8>,
        strings: Vec<u8>,
    }

    impl Builder {
        fn u32(&mut self, v: u32) -> &mut Self {
            self.structure.extend_from_slice(&v.to_be_bytes());
            self
        }
        fn begin(&mut self, name: &str) -> &mut Self {
            self.u32(BEGIN_NODE);
            self.structure.extend_from_slice(name.as_bytes());
            self.structure.push(0);
            while !self.structure.len().is_multiple_of(4) {
                self.structure.push(0);
            }
            self
        }
        fn end(&mut self) -> &mut Self {
            self.u32(END_NODE)
        }
        fn prop(&mut self, name: &str, value: &[u8]) -> &mut Self {
            let off = self.strings.len() as u32;
            self.strings.extend_from_slice(name.as_bytes());
            self.strings.push(0);
            self.u32(PROP).u32(value.len() as u32).u32(off);
            self.structure.extend_from_slice(value);
            while !self.structure.len().is_multiple_of(4) {
                self.structure.push(0);
            }
            self
        }
        fn finish(&mut self) -> Vec<u8> {
            self.u32(END);
            let rsv: [u64; 4] = [0x4000_0000, 0x20_0000, 0, 0];
            let off_rsv = 40;
            let off_struct = off_rsv + 32;
            let off_strings = off_struct + self.structure.len();
            let total = off_strings + self.strings.len();
            let mut out = Vec::new();
            for v in [
                MAGIC,
                total as u32,
                off_struct as u32,
                off_strings as u32,
                off_rsv as u32,
                17,
                16,
                0,
                self.strings.len() as u32,
                self.structure.len() as u32,
            ] {
                out.extend_from_slice(&v.to_be_bytes());
            }
            for v in rsv {
                out.extend_from_slice(&v.to_be_bytes());
            }
            out.extend_from_slice(&self.structure);
            out.extend_from_slice(&self.strings);
            out
        }
    }

    fn sample() -> Vec<u8> {
        let mut b = Builder::default();
        b.begin("")
            .prop("#address-cells", &2u32.to_be_bytes())
            .prop("#size-cells", &2u32.to_be_bytes())
            .begin("chosen")
            .prop("bootargs", b"console=ttyAMA0 trace=sched\0")
            .end()
            .begin("memory@40000000")
            .prop("device_type", b"memory\0")
            .prop(
                "reg",
                &[0, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0x10, 0, 0, 0],
            )
            .end()
            .begin("cpus")
            .prop("#address-cells", &1u32.to_be_bytes())
            .prop("#size-cells", &0u32.to_be_bytes())
            .begin("cpu@0")
            .prop("reg", &0u32.to_be_bytes())
            .end()
            .u32(NOP)
            .begin("cpu@1")
            .prop("reg", &1u32.to_be_bytes())
            .end()
            .end()
            .begin("pl011@9000000")
            .prop("compatible", b"arm,pl011\0arm,primecell\0")
            .prop("reg", &[0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0])
            .end()
            .end();
        b.finish()
    }

    #[test]
    fn reads_nodes_properties_and_reg() {
        let blob = sample();
        let fdt = Fdt::new(&blob).unwrap();
        assert_eq!(fdt.size(), blob.len());
        assert_eq!(
            fdt.find("/chosen").unwrap().prop_str("bootargs"),
            Some("console=ttyAMA0 trace=sched")
        );

        let root = fdt.root().unwrap();
        let mem = fdt.find("/memory").unwrap();
        assert_eq!(mem.name(), "memory@40000000");
        let regs: Vec<_> = mem.reg(root.child_cells()).collect();
        assert_eq!(regs, [(0x4000_0000, 0x1000_0000)]);

        let cpus = fdt.find("/cpus").unwrap();
        let ids: Vec<_> = cpus
            .children()
            .flat_map(|c| c.reg(cpus.child_cells()).map(|r| r.0))
            .collect();
        assert_eq!(ids, [0, 1]);

        let (uart, cells) = fdt.find_compatible("arm,primecell").unwrap();
        assert_eq!(uart.reg(cells).next(), Some((0x900_0000, 0x1000)));
        assert!(fdt.find_compatible("arm,gic-v3").is_none());
        assert_eq!(
            fdt.reservations().collect::<Vec<_>>(),
            [(0x4000_0000, 0x20_0000)]
        );
    }

    #[test]
    fn rejects_bad_headers() {
        let blob = sample();
        assert_eq!(Fdt::new(&blob[..20]).err(), Some(FdtError::Truncated));
        assert_eq!(
            Fdt::new(&blob[..blob.len() - 1]).err(),
            Some(FdtError::Truncated)
        );
        let mut bad = blob.clone();
        bad[0] = 0;
        assert_eq!(Fdt::new(&bad).err(), Some(FdtError::BadMagic));
        let mut bad = blob.clone();
        bad[8..12].copy_from_slice(&0xffff_fff0u32.to_be_bytes());
        assert_eq!(Fdt::new(&bad).err(), Some(FdtError::BadLayout));
        let mut bad = blob.clone();
        bad[27] = 18;
        assert_eq!(Fdt::new(&bad).err(), Some(FdtError::BadVersion));
    }

    /// Any corruption of the blob may hide nodes but must never panic or loop.
    #[test]
    #[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
    fn survives_every_single_byte_corruption() {
        let blob = sample();
        for i in 0..blob.len() {
            for flip in [0x01u8, 0x80, 0xff] {
                let mut bad = blob.clone();
                bad[i] ^= flip;
                let Ok(fdt) = Fdt::new(&bad) else { continue };
                let mut nodes = 0;
                fdt.visit(|n, cells| {
                    nodes += 1;
                    let _ = n.reg(cells).take(64).count();
                    let _ = n.props().count();
                    None::<()>
                });
                assert!(nodes <= 64, "byte {i}: walked {nodes} nodes");
                let _ = fdt.reservations().take(64).count();
                let _ = fdt.find("/cpus/cpu");
            }
        }
    }
}

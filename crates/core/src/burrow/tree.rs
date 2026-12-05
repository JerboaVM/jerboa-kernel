//! Extent trees: where the blocks of a file are.
//!
//! A B+tree keyed by logical block. The root is in the inode (nine
//! entries); below it, nodes are whole blocks. Leaves hold extents, index
//! nodes hold children. An index entry's key is a lower bound for its
//! child's keys, and the first child of a node also takes whatever is
//! below its key.
//!
//! Extents are only ever added anywhere and removed from the end
//! (truncation), which is all a file system without hole punching needs,
//! and keeps the tree free of rebalancing.

use alloc::vec::Vec;

use super::format::*;
use super::{Fs, FsError};

/// What is at a logical block of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapping {
    /// `len` blocks from the one asked for are at `physical` onwards.
    Mapped { physical: u64, len: u32 },
    /// Nothing is allocated from the block asked for up to `until`
    /// (exclusive; `None` when no extent follows).
    Hole { until: Option<u32> },
}

fn child_index(entries: &[Entry], block: u32) -> usize {
    entries
        .partition_point(|e| e.key <= block)
        .saturating_sub(1)
}

impl Fs {
    fn node(&mut self, block: u64, owner: u32, depth: u16) -> Result<Node, FsError> {
        let blocks = self.sb.blocks;
        Node::parse_block(
            self.sealed_data(block, NODE_MAGIC, NODE_SUM)?,
            owner,
            depth,
            blocks,
        )
        .map_err(FsError::Corrupt)
    }

    fn put_node(&mut self, block: u64, owner: u32, node: &Node) -> Result<(), FsError> {
        node.write_block(owner, self.rewrite(block)?);
        Ok(())
    }

    /// Finds what is at logical block `block` in the tree under `root`.
    pub(super) fn tree_lookup(
        &mut self,
        root: &Node,
        owner: u32,
        block: u32,
    ) -> Result<Mapping, FsError> {
        // The nearest key above `block` seen on the way down bounds a hole.
        let mut until: Option<u32> = None;
        let blocks = self.sb.blocks;
        let mut depth = root.depth;
        let mut step = root.step(block);
        loop {
            if depth == 0 {
                if let Some(e) = step.entry {
                    let offset = block - e.key;
                    if offset < e.len {
                        return Ok(Mapping::Mapped {
                            physical: e.ptr + u64::from(offset),
                            len: e.len - offset,
                        });
                    }
                }
                return Ok(Mapping::Hole {
                    until: step.next.or(until),
                });
            }
            let Some(child) = step.entry else {
                return Err(FsError::Corrupt("an index node of an extent tree is empty"));
            };
            if let Some(next) = step.next {
                until = Some(next);
            }
            depth -= 1;
            // A lookup is what every read of an inode costs: it searches
            // the node where it is instead of decoding all of it.
            step = Node::step_in_block(
                self.sealed_data(child.ptr, NODE_MAGIC, NODE_SUM)?,
                owner,
                depth,
                blocks,
                block,
            )
            .map_err(FsError::Corrupt)?;
        }
    }

    /// The physical block right after the file's last one: where its next
    /// extent would best go.
    pub(super) fn tree_goal(&mut self, root: &Node, owner: u32) -> Result<Option<u64>, FsError> {
        let mut node = root.clone();
        loop {
            let Some(last) = node.entries.last().copied() else {
                return Ok(None);
            };
            if node.depth == 0 {
                return Ok(Some(last.ptr + u64::from(last.len)));
            }
            node = self.node(last.ptr, owner, node.depth - 1)?;
        }
    }

    /// Adds an extent to `node`. Returns the entry of a new right sibling
    /// if the node had to split.
    fn insert_into(
        &mut self,
        node: &mut Node,
        owner: u32,
        capacity: usize,
        extent: Entry,
    ) -> Result<Option<Entry>, FsError> {
        let at;
        if node.depth == 0 {
            let pos = node.entries.partition_point(|e| e.key < extent.key);
            let joins_prev = pos > 0 && {
                let p = node.entries[pos - 1];
                u64::from(p.key) + u64::from(p.len) == u64::from(extent.key)
                    && p.ptr + u64::from(p.len) == extent.ptr
                    && p.len + extent.len <= EXTENT_MAX
            };
            let joins_next = pos < node.entries.len() && {
                let n = node.entries[pos];
                u64::from(extent.key) + u64::from(extent.len) == u64::from(n.key)
                    && extent.ptr + u64::from(extent.len) == n.ptr
                    && n.len + extent.len <= EXTENT_MAX
            };
            if joins_prev {
                node.entries[pos - 1].len += extent.len;
                // The gap between two extents may have just closed.
                if joins_next && node.entries[pos - 1].len + node.entries[pos].len <= EXTENT_MAX {
                    node.entries[pos - 1].len += node.entries[pos].len;
                    node.entries.remove(pos);
                }
                return Ok(None);
            }
            if joins_next {
                let n = &mut node.entries[pos];
                n.key = extent.key;
                n.ptr = extent.ptr;
                n.len += extent.len;
                return Ok(None);
            }
            node.entries.insert(pos, extent);
            at = pos;
        } else {
            if node.entries.is_empty() {
                return Err(FsError::Corrupt("an index node of an extent tree is empty"));
            }
            let i = child_index(&node.entries, extent.key);
            let child_block = node.entries[i].ptr;
            let before = self.node(child_block, owner, node.depth - 1)?;
            let mut child = before.clone();
            let split = self.insert_into(&mut child, owner, NODE_ENTRIES, extent)?;
            // The first child takes keys below its own: keep its key a
            // lower bound.
            if extent.key < node.entries[i].key {
                node.entries[i].key = extent.key;
            }
            if child != before {
                self.put_node(child_block, owner, &child)?;
            }
            match split {
                None => return Ok(None),
                Some(sibling) => {
                    node.entries.insert(i + 1, sibling);
                    at = i + 1;
                }
            }
        }
        if node.entries.len() <= capacity {
            return Ok(None);
        }
        // A file that grows at its end fills its last node again and
        // again: leave the full node behind instead of two halves.
        let cut = if at == node.entries.len() - 1 {
            at
        } else {
            node.entries.len() / 2
        };
        let right = Node {
            depth: node.depth,
            entries: node.entries.split_off(cut),
        };
        let block = self.alloc_meta()?;
        self.fresh(block)?;
        self.put_node(block, owner, &right)?;
        Ok(Some(Entry {
            key: right.entries[0].key,
            len: 0,
            ptr: block,
        }))
    }

    /// Adds an extent that overlaps nothing to the tree under `root`. The
    /// caller has checked [`Fs::need_headroom`].
    pub(super) fn tree_insert(
        &mut self,
        root: &mut Node,
        owner: u32,
        extent: Entry,
    ) -> Result<(), FsError> {
        debug_assert!(extent.len > 0 && extent.len <= EXTENT_MAX);
        // The root never splits: when it overflows, its entries move down.
        let split = self.insert_into(root, owner, usize::MAX, extent)?;
        debug_assert!(split.is_none());
        if root.entries.len() > ROOT_ENTRIES {
            if root.depth >= DEPTH_MAX {
                return Err(FsError::Corrupt(
                    "an extent tree is deeper than the format allows",
                ));
            }
            // The root's entries move down into a block of their own and
            // the tree grows by one level.
            let block = self.alloc_meta()?;
            self.fresh(block)?;
            let child = Node {
                depth: root.depth,
                entries: core::mem::take(&mut root.entries),
            };
            self.put_node(block, owner, &child)?;
            root.entries.push(Entry {
                key: child.entries[0].key,
                len: 0,
                ptr: block,
            });
            root.depth += 1;
        }
        Ok(())
    }

    fn truncate_node(
        &mut self,
        node: &mut Node,
        owner: u32,
        from: u32,
        meta: bool,
        freed: &mut u64,
    ) -> Result<(), FsError> {
        if node.depth == 0 {
            while let Some(last) = node.entries.last_mut() {
                if last.key >= from {
                    let gone = node.entries.pop().expect("the last entry exists");
                    self.free_blocks(gone.ptr, u64::from(gone.len), meta)?;
                    *freed += u64::from(gone.len);
                } else if u64::from(last.key) + u64::from(last.len) > u64::from(from) {
                    let keep = from - last.key;
                    let (start, len) = (last.ptr + u64::from(keep), u64::from(last.len - keep));
                    last.len = keep;
                    self.free_blocks(start, len, meta)?;
                    *freed += len;
                    break;
                } else {
                    break;
                }
            }
            return Ok(());
        }
        while let Some(last) = node.entries.last().copied() {
            let mut child = self.node(last.ptr, owner, node.depth - 1)?;
            self.truncate_node(&mut child, owner, from, meta, freed)?;
            if child.entries.is_empty() {
                self.free_blocks(last.ptr, 1, true)?;
                node.entries.pop();
            } else {
                self.put_node(last.ptr, owner, &child)?;
                break;
            }
        }
        Ok(())
    }

    /// Removes everything from logical block `from` on and frees it.
    /// `meta` says whether the tree's blocks hold metadata (a directory's
    /// do), which decides when they can be used again. Returns the blocks
    /// freed, not counting the tree's own nodes.
    pub(super) fn tree_truncate(
        &mut self,
        root: &mut Node,
        owner: u32,
        from: u32,
        meta: bool,
    ) -> Result<u64, FsError> {
        let mut freed = 0;
        self.truncate_node(root, owner, from, meta, &mut freed)?;
        if root.entries.is_empty() {
            root.depth = 0;
        }
        Ok(freed)
    }

    /// Calls `visit` for every node block and every extent of the tree,
    /// in key order. For the checker and the tools.
    pub(super) fn tree_walk(
        &mut self,
        root: &Node,
        owner: u32,
        visit: &mut dyn FnMut(TreeItem) -> Result<(), FsError>,
    ) -> Result<(), FsError> {
        for e in root.entries.clone() {
            if root.depth == 0 {
                visit(TreeItem::Extent(e))?;
            } else {
                visit(TreeItem::Node(e.ptr))?;
                let child = self.node(e.ptr, owner, root.depth - 1)?;
                if child.entries[0].key < e.key {
                    return Err(FsError::Corrupt(
                        "an extent node holds keys below its parent's",
                    ));
                }
                self.tree_walk(&child, owner, visit)?;
            }
        }
        Ok(())
    }

    /// Every extent of the tree, in order.
    pub(super) fn tree_extents(&mut self, root: &Node, owner: u32) -> Result<Vec<Entry>, FsError> {
        let mut out = Vec::new();
        self.tree_walk(root, owner, &mut |item| {
            if let TreeItem::Extent(e) = item {
                out.push(e);
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// What [`Fs::tree_walk`] visits.
pub(super) enum TreeItem {
    /// A block that holds a node of the tree.
    Node(u64),
    Extent(Entry),
}

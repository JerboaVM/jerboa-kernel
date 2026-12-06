//! A TFS file system somebody else wrote: whatever its bytes are, the
//! reader refuses it or gives back a tree that can be walked to its end
//! without reading outside the source.
#![no_main]

use std::cell::Cell;

use jk_core::tfs::{Kind, Source, Unread, Volume};
use libfuzzer_sys::fuzz_target;

/// The bytes, and how many were read past them.
struct Bytes<'a>(&'a [u8], Cell<u32>);

impl Source for Bytes<'_> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Unread> {
        let part = usize::try_from(offset)
            .ok()
            .and_then(|start| self.0.get(start..start.checked_add(buf.len())?));
        match part {
            Some(part) => {
                buf.copy_from_slice(part);
                Ok(())
            }
            None => {
                self.1.set(self.1.get() + 1);
                Err(Unread)
            }
        }
    }
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
}

/// What the reader may hold of a log: more than any input here has.
const LOG_LIMIT: u64 = 1 << 20;
/// Names walked before the walk is given up: a tree can name one
/// directory in many places, and the reader says so by handing the same
/// node again, which the converter refuses; here it only has to end.
const WALK: usize = 4096;

fuzz_target!(|data: &[u8]| {
    let source = Bytes(data, Cell::new(0));
    let Ok(vol) = Volume::open(source, LOG_LIMIT) else {
        return;
    };
    // Opening checks every length against the source before it reads.
    assert_eq!(vol.source().1.get(), 0);
    let _ = vol.manifest();
    let mut left = WALK;
    let mut todo = vec![vol.root()];
    let mut buf = [0u8; 4096];
    while let Some(node) = todo.pop() {
        if left == 0 {
            break;
        }
        left -= 1;
        let _ = (vol.times(node), vol.others(node), vol.read_only(node));
        match vol.kind(node) {
            Kind::Directory => todo.extend(vol.children(node).into_iter().map(|(_, n)| n)),
            Kind::Symlink => {
                let _ = vol.link_target(node);
            }
            Kind::Socket => {}
            Kind::File => {
                let size = vol.size(node);
                let Ok(extents) = vol.extents(node) else {
                    continue;
                };
                for extent in extents.iter().take(64) {
                    // Extents were checked to lie inside the source: a
                    // read of one never falls outside.
                    let len = (extent.blocks * 512).min(buf.len() as u64) as usize;
                    let before = vol.source().1.get();
                    let _ = vol.read_extent(extent, 0, &mut buf[..len]);
                    assert_eq!(vol.source().1.get(), before, "size {size}");
                }
            }
        }
    }
});

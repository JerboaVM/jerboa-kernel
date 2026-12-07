//! Block devices as the storage code sees them.
//!
//! The file systems in this crate are written against [`BlockDevice`] and
//! nothing else, so the same code runs in the kernel on a virtio disk, in
//! the host tools on an image file, and in the tests on the crash bench
//! ([`crash`]), which is where its durability is proved.

#[cfg(any(test, feature = "std"))]
pub mod crash;

/// Bytes in a sector, the unit every device address is in.
pub const SECTOR: usize = 512;

/// Why a request to a device failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// The request goes past the end of the device, or its length is not a
    /// whole number of sectors.
    OutOfRange,
    /// The device reported an error. After a failed write or flush nothing
    /// written since the last successful flush can be assumed durable.
    Device,
    /// A write to a read-only device.
    ReadOnly,
    /// The device does not offer the operation.
    Unsupported,
}

/// A disk: an array of sectors with a volatile write cache.
///
/// The guarantees are the ones the VMM contract gives for virtio-blk and no
/// more:
///
/// - a write that returned is visible to later reads, but is durable only
///   once a later `flush` has returned `Ok`;
/// - on a crash, each write since the last successful flush is on the disk
///   wholly, partly (any subset of its sectors) or not at all, independently
///   of the others;
/// - a sector is written atomically;
/// - the contents of a discarded range are undefined until written again.
pub trait BlockDevice: Send + Sync {
    /// The size of the device in sectors.
    fn sectors(&self) -> u64;

    /// Reads `buf.len() / SECTOR` sectors starting at `sector`.
    fn read(&self, sector: u64, buf: &mut [u8]) -> Result<(), IoError>;

    /// Writes `buf.len() / SECTOR` sectors starting at `sector`.
    fn write(&self, sector: u64, buf: &[u8]) -> Result<(), IoError>;

    /// Makes every write that has returned durable.
    fn flush(&self) -> Result<(), IoError>;

    /// Tells the device that `count` sectors from `sector` hold nothing
    /// worth keeping, so the host can release their storage.
    fn discard(&self, sector: u64, count: u64) -> Result<(), IoError> {
        let _ = (sector, count);
        Err(IoError::Unsupported)
    }

    /// Whether `discard` does anything on this device.
    fn can_discard(&self) -> bool {
        false
    }

    /// Whether writes are refused.
    fn read_only(&self) -> bool {
        false
    }
}

/// Checks that a request of `len` bytes at `sector` fits a device of
/// `sectors` sectors and returns its length in sectors.
pub fn check_range(sectors: u64, sector: u64, len: usize) -> Result<u64, IoError> {
    if !len.is_multiple_of(SECTOR) {
        return Err(IoError::OutOfRange);
    }
    let count = (len / SECTOR) as u64;
    match sector.checked_add(count) {
        Some(end) if end <= sectors => Ok(count),
        _ => Err(IoError::OutOfRange),
    }
}

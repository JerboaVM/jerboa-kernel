//! The mounts the host asks for.
//!
//! The control channel names each one: a volume on a disk, by the slot of
//! the disk or by the label of its file system, or a folder of the host,
//! and the path it goes on. A path that does not exist is made, with the
//! directories above it. A mount that cannot be set up is said on the
//! console and the program starts without it: whether it can run so is
//! the program's to find out, as it would on a path that is empty.

use alloc::sync::Arc;

use jk_core::abi::errno::Errno;
use jk_core::control::{MOUNT_SHARE, MOUNT_VOLUME, Mount};

use super::disk::{self, MountError};
use crate::dev::blk::Disk;
use crate::klog;

/// The disk a mount names: by slot when it gives one, by label otherwise.
/// The root disk is never a candidate.
fn disk_of(mount: &Mount) -> Option<(usize, &'static Arc<Disk>)> {
    let mut disks = crate::dev::disks().iter().enumerate().skip(1);
    if mount.slot != 0 {
        disks.find(|(_, disk)| disk.slot() == mount.slot)
    } else {
        disks.find(|(_, disk)| disk::label(disk).is_some_and(|label| label == mount.label))
    }
}

/// Sets up `mounts`, in the order given: a mount may go on a path inside
/// an earlier one.
pub fn set_up(mounts: &[Mount]) {
    for mount in mounts {
        match mount.class {
            MOUNT_VOLUME => {
                let Some((index, disk)) = disk_of(mount) else {
                    klog!(
                        "mount {}: no disk in slot {} or with the label {:?}",
                        mount.path,
                        mount.slot,
                        mount.label
                    );
                    continue;
                };
                if mount.read_only && !disk.is_read_only() {
                    // The disk decides: a mount cannot be less than its
                    // disk allows, and the host attaches a volume that
                    // is to be read-only as a read-only disk.
                    klog!(
                        "mount {}: asked for read-only on a disk that can be written; it is mounted as the disk is",
                        mount.path
                    );
                }
                report(
                    &mount.path,
                    "disk",
                    index,
                    disk::mount_at(disk, index, &mount.path),
                );
            }
            MOUNT_SHARE => {
                let found = crate::dev::shares()
                    .iter()
                    .enumerate()
                    .find(|(_, channel)| {
                        if mount.slot != 0 {
                            channel.slot() == mount.slot
                        } else {
                            channel.tag() == mount.label
                        }
                    });
                let Some((index, channel)) = found else {
                    klog!(
                        "mount {}: no folder of the host in slot {} or with the tag {:?}",
                        mount.path,
                        mount.slot,
                        mount.label
                    );
                    continue;
                };
                report(
                    &mount.path,
                    "folder",
                    index,
                    disk::mount_share(channel, index, &mount.path),
                );
            }
            class => klog!("mount {}: unknown class {class}", mount.path),
        }
    }
}

/// Says on the console why a mount was not made.
fn report(path: &str, what: &str, index: usize, result: Result<(), MountError>) {
    match result {
        Ok(()) => {}
        Err(MountError::NoDisk) => klog!("mount {path}: no such {what}"),
        Err(MountError::NoFileSystem) => {
            klog!("mount {path}: {what} {index} holds no file system this kernel reads");
        }
        Err(MountError::InUse) => klog!("mount {path}: {what} {index} is mounted already"),
        Err(MountError::Fs(e)) => {
            klog!("mount {path}: the file system of {what} {index} does not mount: {e:?}");
        }
        Err(MountError::Host(e)) => klog!(
            "mount {path}: the host does not serve {what} {index} as this kernel asks (error {})",
            e.0
        ),
        Err(MountError::Path(Errno::ENOTDIR)) => {
            klog!("mount {path}: a name on the way there is not a directory");
        }
        Err(MountError::Path(Errno::EROFS)) => {
            klog!("mount {path}: the path is not there and what it would be made in is read-only")
        }
        Err(MountError::Path(Errno::EXDEV)) => {
            klog!("mount {path}: the path is inside a folder of the host");
        }
        Err(MountError::Path(e)) => klog!(
            "mount {path}: the path cannot be reached or made (error {})",
            e.0
        ),
    }
}

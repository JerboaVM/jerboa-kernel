//! Formats and algorithms of the Jerboa kernel that need no hardware.
//!
//! Everything here is safe Rust and runs on the host under `cargo test`: the
//! parsers of what the VMM or a disk hands the kernel (device tree, ELF, and
//! later the image formats) and the bookkeeping the memory manager is built
//! on. The kernel proper links this crate; nothing here may assume a target.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod abi;
pub mod block;
pub mod buddy;
pub mod burrow;
pub mod chacha;
pub mod control;
pub mod elf;
pub mod fdt;
pub mod filelock;
pub mod layout;
pub mod manifest;
pub mod net;
pub mod netlink;
pub mod p9;
pub mod pci;
pub mod readahead;
pub mod runset;
pub mod tfs;
pub mod vdso;
pub mod virtq;
pub mod vsock;

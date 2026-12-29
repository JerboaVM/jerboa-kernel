//! Memory management.

pub mod frames;
pub mod shm;
pub mod space;

pub use space::{AddressSpace, Backing, Inherit, Perm, Place};

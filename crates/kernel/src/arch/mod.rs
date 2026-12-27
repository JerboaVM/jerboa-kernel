//! What differs between the two architectures above the hardware layer.

#[cfg(target_arch = "x86_64")]
#[path = "x86_64.rs"]
mod imp;

#[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
#[path = "aarch64.rs"]
mod imp;

pub use imp::*;

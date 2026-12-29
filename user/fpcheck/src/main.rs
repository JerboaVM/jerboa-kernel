//! Checks ARM64 floating point to the bit (see `arm64`). There is nothing
//! to check on another architecture.

#[cfg(target_arch = "aarch64")]
mod arm64;

fn main() {
    #[cfg(target_arch = "aarch64")]
    arm64::main();
}

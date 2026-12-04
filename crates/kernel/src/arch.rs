//! What differs between the two architectures above the hardware layer.

use jk_core::abi::syscalls::Arch;

#[cfg(target_arch = "x86_64")]
mod imp {
    use super::Arch;

    pub const NAME: &str = "x86_64";
    pub const ARCH: Arch = Arch::X86_64;
    /// `AT_HWCAP` on x86_64 is CPUID.1:EDX; programs read CPUID themselves,
    /// so the baseline every x86_64 CPU has is enough.
    pub const HWCAP: usize = 0x178b_fbff;
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use super::Arch;

    pub const NAME: &str = "aarch64";
    pub const ARCH: Arch = Arch::Aarch64;
    /// `AT_HWCAP`: floating point and Advanced SIMD, which the kernel saves
    /// and restores. More is advertised once it is probed from the CPU.
    pub const HWCAP: usize = 0b11;
}

pub use imp::*;

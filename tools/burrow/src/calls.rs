//! What a program asks of the kernel that the kernel does not give: the
//! system calls its code makes, read by `jk_core::abi::uses`, against the
//! kernel's own table.

use jk_core::abi::syscalls::{Arch, Info, Level, lookup};
use jk_core::abi::uses::scan;

/// The most of a program read: past it, the check is skipped.
pub const MAX_PROGRAM: u64 = 1 << 30;

/// A program's system calls, by what the kernel does with them.
#[derive(Default)]
pub struct Report {
    pub arch: Option<Arch>,
    /// Numbers the kernel has no call for: the program gets ENOSYS.
    pub missing: Vec<u16>,
    pub stubs: Vec<&'static Info>,
    pub partial: Vec<&'static Info>,
    pub full: Vec<&'static Info>,
    /// Traps whose number the code does not fix.
    pub unknown: usize,
}

/// Reads the program `bytes`. Not an ELF file (a script, say): `Err` with
/// why.
pub fn check(bytes: &[u8]) -> Result<Report, String> {
    let (arch, uses) = scan(bytes).map_err(|e| format!("not a program this kernel runs: {e:?}"))?;
    let mut r = Report {
        arch: Some(arch),
        unknown: uses.unknown,
        ..Report::default()
    };
    for n in uses.numbers {
        match lookup(arch, n.into()) {
            None => r.missing.push(n),
            Some(i) if i.level == Level::Stub => r.stubs.push(i),
            Some(i) if i.level == Level::Partial => r.partial.push(i),
            Some(i) => r.full.push(i),
        }
    }
    Ok(r)
}

/// Why a call the kernel lacks is not worth a warning, or what it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// Starting another program, or preparing what one starts with: one
    /// program per VM, by design. Go links them with `os/exec`.
    ByDesign,
    /// The standard libraries that make it do without when told ENOSYS.
    FallsBack,
    /// A call a program may need.
    Missing,
}

/// A Linux call the kernel does not have, by name: those programs are
/// found to make, so a warning can name them.
pub struct Known {
    pub name: &'static str,
    pub x86_64: u16,
    pub aarch64: u16,
    pub why: Why,
}

macro_rules! known {
    ($($name:literal $x86:literal $arm:literal $why:ident;)*) => {
        &[$(Known { name: $name, x86_64: $x86, aarch64: $arm, why: Why::$why },)*]
    };
}

/// Every row is checked against the kernel's table by a test: a call the
/// kernel comes to have must leave this list.
pub const KNOWN: &[Known] = known! {
    "execve" 59 221 ByDesign;
    "execveat" 322 281 ByDesign;
    "chroot" 161 51 ByDesign;
    "pivot_root" 155 41 ByDesign;
    "mount" 165 40 ByDesign;
    "umount2" 166 39 ByDesign;
    "unshare" 272 97 ByDesign;
    "capset" 126 91 ByDesign;
    "ptrace" 101 117 ByDesign;
    "splice" 275 76 FallsBack;
    "tee" 276 77 FallsBack;
    "copy_file_range" 326 285 FallsBack;
    "fchmodat2" 452 452 FallsBack;
    "sched_setparam" 142 118 Missing;
    "sched_getparam" 143 121 Missing;
    "sched_setscheduler" 144 119 Missing;
    "sched_getscheduler" 145 120 Missing;
    "sched_get_priority_max" 146 125 Missing;
    "sched_get_priority_min" 147 126 Missing;
    "getpriority" 140 141 Missing;
    "setpriority" 141 140 Missing;
    "sethostname" 170 161 Missing;
    "setdomainname" 171 162 Missing;
    "settimeofday" 164 170 Missing;
    "adjtimex" 159 171 Missing;
    "syslog" 103 116 Missing;
    "acct" 163 89 Missing;
    "mknodat" 259 33 Missing;
    "setxattr" 188 5 Missing;
    "lsetxattr" 189 6 Missing;
    "fsetxattr" 190 7 Missing;
    "getxattr" 191 8 Missing;
    "lgetxattr" 192 9 Missing;
    "fgetxattr" 193 10 Missing;
    "listxattr" 194 11 Missing;
    "llistxattr" 195 12 Missing;
    "flistxattr" 196 13 Missing;
    "removexattr" 197 14 Missing;
    "lremovexattr" 198 15 Missing;
    "fremovexattr" 199 16 Missing;
};

/// The call the kernel lacks with number `n` on `arch`, if it is known.
pub fn known(arch: Option<Arch>, n: u16) -> Option<&'static Known> {
    KNOWN.iter().find(|k| match arch {
        Some(Arch::X86_64) => k.x86_64 == n,
        Some(Arch::Aarch64) => k.aarch64 == n,
        None => false,
    })
}

/// `n` by name when it is known, by number otherwise.
pub fn describe(arch: Option<Arch>, n: u16) -> String {
    match known(arch, n) {
        Some(k) => format!("{} ({n})", k.name),
        None => format!("number {n}"),
    }
}

pub fn arch_name(arch: Option<Arch>) -> &'static str {
    match arch {
        Some(Arch::Aarch64) => "aarch64",
        Some(Arch::X86_64) => "x86_64",
        None => "unknown",
    }
}

/// The lines an image build prints about `program`: the calls it makes
/// that the kernel lacks and that may matter. Not those it lacks by
/// design or that programs do without, nor those it answers with a fixed
/// result: `burrow syscalls` lists them all.
pub fn warnings(program: &str, r: &Report) -> Vec<String> {
    let worth: Vec<String> = r
        .missing
        .iter()
        .filter(|&&n| known(r.arch, n).is_none_or(|k| k.why == Why::Missing))
        .map(|&n| describe(r.arch, n))
        .collect();
    if worth.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "{program} makes system calls this kernel does not have ({}): {}. Where it makes them it gets ENOSYS, and the kernel logs the number; if the program needs one, it will not work as it should",
        arch_name(r.arch),
        worth.join(", ")
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ARM64 executable whose code is `words`.
    fn program(words: &[u32]) -> Vec<u8> {
        let mut f = vec![0u8; 0x200];
        f[..4].copy_from_slice(b"\x7fELF");
        f[4] = 2;
        f[5] = 1;
        f[6] = 1;
        f[16..18].copy_from_slice(&2u16.to_le_bytes());
        f[18..20].copy_from_slice(&183u16.to_le_bytes());
        f[20..24].copy_from_slice(&1u32.to_le_bytes());
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[54..56].copy_from_slice(&56u16.to_le_bytes());
        f[56..58].copy_from_slice(&1u16.to_le_bytes());
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let p = &mut f[64..120];
        p[0..4].copy_from_slice(&1u32.to_le_bytes());
        p[4..8].copy_from_slice(&5u32.to_le_bytes());
        p[8..16].copy_from_slice(&0x100u64.to_le_bytes());
        p[16..24].copy_from_slice(&0x40_1100u64.to_le_bytes());
        p[32..40].copy_from_slice(&(code.len() as u64).to_le_bytes());
        p[40..48].copy_from_slice(&0x100u64.to_le_bytes());
        f[0x100..0x100 + code.len()].copy_from_slice(&code);
        f
    }

    fn call(n: u32) -> [u32; 2] {
        [0xd280_0008 | (n << 5), 0xd400_0001]
    }

    #[test]
    fn a_missing_call_and_a_stub_are_told() {
        let stub = jk_core::abi::syscalls::TABLE
            .iter()
            .find(|i| i.level == Level::Stub && i.aarch64.is_some())
            .expect("the table has stubs");
        let n = u32::from(stub.aarch64.unwrap());
        let words: Vec<u32> = [call(64), call(400), call(n)].concat();
        let r = check(&program(&words)).unwrap();
        assert_eq!(r.missing, [400]);
        assert_eq!(r.full.iter().map(|i| i.name).collect::<Vec<_>>(), ["write"]);
        assert_eq!(
            r.stubs.iter().map(|i| i.name).collect::<Vec<_>>(),
            [stub.name]
        );
        let said = warnings("/program", &r);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("(aarch64): number 400."), "{}", said[0]);
        assert!(
            !said[0].contains(stub.name),
            "a stub is not warned of: {}",
            said[0]
        );
    }

    #[test]
    fn what_is_lacking_by_design_or_done_without_is_not_warned_about() {
        // execve, copy_file_range and sched_setscheduler.
        let words: Vec<u32> = [call(221), call(285), call(119)].concat();
        let r = check(&program(&words)).unwrap();
        assert_eq!(r.missing, [119, 221, 285]);
        let said = warnings("/program", &r);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains(": sched_setscheduler (119)."),
            "{}",
            said[0]
        );
    }

    #[test]
    fn the_known_calls_are_ones_the_kernel_lacks() {
        for k in KNOWN {
            for (arch, n) in [(Arch::X86_64, k.x86_64), (Arch::Aarch64, k.aarch64)] {
                assert!(
                    lookup(arch, n.into()).is_none(),
                    "{} ({n} on {arch:?}) is in the kernel's table: take it out of KNOWN",
                    k.name
                );
                assert_eq!(
                    known(Some(arch), n).map(|k| k.name),
                    Some(k.name),
                    "{n} twice on {arch:?}"
                );
            }
        }
    }

    #[test]
    fn a_program_that_makes_only_calls_the_kernel_has_is_not_warned_about() {
        let r = check(&program(&call(64))).unwrap();
        assert!(warnings("/program", &r).is_empty());
    }

    #[test]
    fn a_script_is_not_a_program_to_read() {
        assert!(check(b"#!/bin/sh\necho hi\n").is_err());
    }
}

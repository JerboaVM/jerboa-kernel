//! Names for the addresses of a kernel backtrace.
//!
//! The kernel prints raw addresses when it panics: it carries no symbol
//! table. This reads the table from the kernel's ELF file with `llvm-nm`
//! and rewrites each `  at 0x...` line with the function it falls in.

use std::io::{BufRead, Write};
use std::path::Path;
use std::process::Command;

use crate::{Arch, Options, kernel_path, llvm_tool};

pub struct Symbols {
    /// Function start addresses in ascending order, with their names.
    table: Vec<(u64, String)>,
}

impl Symbols {
    pub fn load(kernel: &Path) -> Result<Symbols, String> {
        let out = Command::new(llvm_tool("llvm-nm")?)
            .args(["--numeric-sort", "--demangle", "--defined-only"])
            .arg(kernel)
            .output()
            .map_err(|e| format!("llvm-nm: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "llvm-nm {}: {}",
                kernel.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let mut table = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.splitn(3, ' ');
            let (Some(addr), Some(kind), Some(name)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            // Code only: a data symbol would name an address it does not contain.
            if !matches!(kind, "T" | "t" | "W" | "w") {
                continue;
            }
            if let Ok(addr) = u64::from_str_radix(addr, 16) {
                table.push((addr, name.to_string()));
            }
        }
        Ok(Symbols { table })
    }

    /// The function `addr` is in and the offset into it.
    pub fn lookup(&self, addr: u64) -> Option<(&str, u64)> {
        let i = self.table.partition_point(|(a, _)| *a <= addr);
        let (start, name) = self.table.get(i.checked_sub(1)?)?;
        // An address far past the last symbol is not in the kernel.
        (addr - start < 1 << 20).then_some((name.as_str(), addr - start))
    }

    /// `line` with a name added if it is a backtrace line.
    pub fn annotate(&self, line: &str) -> String {
        let Some(hex) = line.trim().strip_prefix("at 0x") else {
            return line.to_string();
        };
        // A backtrace holds return addresses: the call is the instruction
        // before, and after a call that never returns the address itself
        // belongs to the next function.
        match u64::from_str_radix(hex.trim(), 16)
            .ok()
            .and_then(|a| self.lookup(a.saturating_sub(1)))
        {
            Some((name, off)) => format!("{line}  {name}+{:#x}", off + 1),
            None => line.to_string(),
        }
    }
}

/// `cargo xtask symbolize`: a saved console log in, the same log with names out.
pub fn filter_stdin(o: &Options) -> Result<u8, String> {
    let arch = o.archs.first().copied().unwrap_or(Arch::host());
    let symbols = Symbols::load(&kernel_path(arch, o.release))?;
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(|e| format!("standard input: {e}"))?;
        writeln!(out, "{}", symbols.annotate(&line))
            .map_err(|e| format!("standard output: {e}"))?;
    }
    Ok(0)
}

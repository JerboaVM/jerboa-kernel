//! `docs/SYSCALLS.md`, generated from the table the kernel dispatches on.

use std::fmt::Write;

use jk_core::abi::syscalls::{Level, TABLE};

use crate::root;

fn render() -> String {
    let mut s = String::from(
        "# System calls\n\n\
         The Linux system calls the Jerboa kernel implements. This file is generated\n\
         from `crates/core/src/abi/syscalls.rs`, the table the kernel dispatches on:\n\
         change the table and run `cargo xtask syscalls`.\n\n\
         A call that is not listed returns `ENOSYS` and is logged once per call number.\n\n\
         - **full**: behaves as on Linux for what one application per VM can observe.\n\
         - **partial**: works for the common cases; the note says what is missing.\n\
         - **stub**: accepted and answered with a fixed result; the note says which.\n\n",
    );
    let count = |l: Level| TABLE.iter().filter(|i| i.level == l).count();
    let _ = writeln!(
        s,
        "{} calls: {} full, {} partial, {} stubs.\n",
        TABLE.len(),
        count(Level::Full),
        count(Level::Partial),
        count(Level::Stub)
    );
    s.push_str("| Call | x86_64 | ARM64 | Level | Note |\n|---|---|---|---|---|\n");
    let number = |n: Option<u16>| n.map_or("n/a".to_string(), |n| n.to_string());
    for i in TABLE {
        let level = match i.level {
            Level::Full => "full",
            Level::Partial => "partial",
            Level::Stub => "stub",
        };
        let _ = writeln!(
            s,
            "| `{}` | {} | {} | {} | {} |",
            i.name,
            number(i.x86_64),
            number(i.aarch64),
            level,
            i.note
        );
    }
    s
}

pub fn run(check: bool) -> Result<u8, String> {
    let path = root().join("docs/SYSCALLS.md");
    let text = render();
    if check {
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
        if on_disk != text {
            return Err(format!(
                "{} is out of date: run `cargo xtask syscalls`",
                path.display()
            ));
        }
        return Ok(0);
    }
    std::fs::create_dir_all(path.parent().expect("docs/ has a parent"))
        .map_err(|e| format!("docs: {e}"))?;
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("wrote {}", path.display());
    Ok(0)
}

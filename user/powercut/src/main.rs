//! Files made durable one step at a time.
//!
//! Each step changes one file (`model.rs` says how), asks for the change
//! to be made durable, and only then writes the step's number to a ledger
//! and syncs that. Whoever holds a record of every write the disk was
//! sent can cut the power between any two of them: the last number the
//! ledger was sent before the cut names a step whose effects, and those
//! of every step before it, must be on the disk. `cargo xtask powercut`
//! is that record and that check.
//!
//! A file that is never synced grows meanwhile, so the kernel's own
//! write-back runs between the steps.
//!
//! Arguments: the directory (default `/work`), the number of steps
//! (default 200), the seed (default 1). It passes on Linux as it is.

mod model;

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use model::{LEDGER, LEDGER_LEN, LEDGER_MAGIC, Model, NOISE, NOISE_SEED, Step, fill};

unsafe extern "C" {
    fn sync();
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn msync(addr: *mut u8, len: usize, flags: i32) -> i32;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

const F_SETFL: i32 = 4;
const EINVAL: i32 = 22;
const O_DSYNC: i32 = 0o10000;
const O_SYNC: i32 = 0o4010000;
const O_DIRECT: i32 = if cfg!(target_arch = "x86_64") {
    0o40000
} else {
    0o200000
};

const PROT_READ_WRITE: i32 = 3;
const MAP_SHARED: i32 = 1;
const MS_SYNC: i32 = 4;

/// Writes `data` over the start of the file through a shared mapping
/// and makes it durable with `msync`.
fn rewrite_mapped(file: &File, data: &[u8]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let failed = || std::io::Error::last_os_error();
    // SAFETY: a new mapping of `data.len()` bytes of a file at least
    // that long; it is written inside its bounds and unmapped here.
    unsafe {
        let map = mmap(
            std::ptr::null_mut(),
            data.len(),
            PROT_READ_WRITE,
            MAP_SHARED,
            file.as_raw_fd(),
            0,
        );
        if map as isize == -1 {
            return Err(failed());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), map, data.len());
        if msync(map, data.len(), MS_SYNC) != 0 {
            return Err(failed());
        }
        if munmap(map, data.len()) != 0 {
            return Err(failed());
        }
    }
    Ok(())
}

/// Writes `data` over the start of the file with `O_DIRECT`, set on the
/// open file as MySQL does, and does not sync it. Linux refuses what is
/// not aligned, and promises less: there it is written and synced.
fn rewrite_direct(file: &File, data: &[u8]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let set = |flags: i32| {
        // SAFETY: a descriptor and numbers.
        match unsafe { fcntl(file.as_raw_fd(), F_SETFL, flags) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    set(O_DIRECT)?;
    match file.write_all_at(data, 0) {
        Err(e) if e.raw_os_error() == Some(EINVAL) => {
            set(0)?;
            file.write_all_at(data, 0)?;
            file.sync_data()
        }
        done => done,
    }
}

fn stream(seed: u64, from: u64, to: u64) -> Vec<u8> {
    let mut data = vec![0; (to - from) as usize];
    fill(seed, from, &mut data);
    data
}

fn run(dir: &Path, steps: u64, seed: u64) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let folder = File::open(dir)?;
    let ledger = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dir.join(LEDGER))?;
    let mut block = [0u8; LEDGER_LEN];
    block[..8].copy_from_slice(&LEDGER_MAGIC);
    ledger.write_all_at(&block, 0)?;
    ledger.sync_all()?;
    let mut noise = File::create(dir.join(NOISE))?;
    folder.sync_all()?;

    let mut model = Model::new(seed);
    for n in 1..=steps {
        let (step, more) = model.step(n);
        noise.write_all(&stream(NOISE_SEED, model.noise, model.noise + more))?;
        match &step {
            Step::Create { name, seed, len } => {
                let mut file = File::create_new(dir.join(name))?;
                file.write_all(&stream(*seed, 0, *len))?;
                file.sync_all()?;
            }
            Step::Append { name, to } => {
                let state = model.files[name];
                let flags = if to % 2 == 1 { O_SYNC } else { 0 };
                let mut file = OpenOptions::new()
                    .append(true)
                    .custom_flags(flags)
                    .open(dir.join(name))?;
                file.write_all(&stream(state.seed, state.len, *to))?;
                if flags == 0 {
                    file.sync_all()?;
                }
            }
            Step::Rewrite { name, seed } => {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(dir.join(name))?;
                let data = stream(*seed, 0, model.files[name].len);
                // Half of them through a mapping of the file.
                if seed % 2 == 1 && !data.is_empty() {
                    rewrite_mapped(&file, &data)?;
                } else if seed % 8 == 2 {
                    let file = OpenOptions::new()
                        .write(true)
                        .custom_flags(O_DSYNC)
                        .open(dir.join(name))?;
                    file.write_all_at(&data, 0)?;
                } else if seed % 8 == 4 {
                    rewrite_direct(&file, &data)?;
                } else {
                    file.write_all_at(&data, 0)?;
                    file.sync_data()?;
                }
            }
            Step::Rename { from, to } => {
                fs::rename(dir.join(from), dir.join(to))?;
                folder.sync_all()?;
            }
            Step::Remove { name } => {
                fs::remove_file(dir.join(name))?;
                // SAFETY: `sync` takes nothing and returns nothing.
                unsafe { sync() };
            }
            Step::Cut { name, to } => {
                let file = OpenOptions::new().write(true).open(dir.join(name))?;
                file.set_len(*to)?;
                file.sync_all()?;
            }
        }
        model.apply(&step, more);
        // The promise: written only after the step's own sync returned.
        ledger.write_all_at(&n.to_le_bytes(), 8)?;
        ledger.sync_data()?;
    }
    Ok(())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| "/work".into());
    let mut number = |default: u64| {
        args.next().map_or(default, |a| {
            a.parse().unwrap_or_else(|e| {
                println!("FAIL: {a:?} is not a number: {e}");
                std::process::exit(2);
            })
        })
    };
    let steps = number(200);
    let seed = number(1);
    match run(Path::new(&dir), steps, seed) {
        Ok(()) => println!("powercut: ok, {steps} steps"),
        Err(e) => {
            println!("FAIL: {e}");
            std::process::exit(1);
        }
    }
}

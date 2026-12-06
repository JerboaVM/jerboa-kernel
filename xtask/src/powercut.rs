//! `cargo xtask powercut`: the power cut at any instant, under the kernel.
//!
//! The crash bench of `jk-core` rebuilds every disk a power cut could
//! leave, from a record of what the file system wrote. That tests the
//! file system and nothing above it. Here the record is made by QEMU
//! (`blklogwrites`) while the real kernel runs a program: the page cache,
//! the write-back, the disk driver and the system calls are in the path.
//!
//! The program (`user/powercut`) makes one change, syncs it, and then
//! writes the step's number to a ledger block. A ledger write in the
//! record is therefore a promise: whatever cut comes after it, that step
//! and every one before it must be on the disk. The checker mounts each
//! disk the bench rebuilds, runs the full check, and compares the files
//! with what the steps promised so far must have left, allowing the one
//! step in flight to be anywhere its guarantees let it be.
//!
//! What the record cannot show: a write the device was still doing when a
//! flush arrived is taken as covered by that flush. The kernel is not
//! given the benefit elsewhere; `jk-core`'s bench is exact about it.

#[path = "../../user/powercut/src/model.rs"]
#[allow(dead_code)]
mod model;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jk_core::block::BlockDevice;
use jk_core::block::crash::{MemDisk, Op, Policy, explore, report};
use jk_core::burrow::{BLOCK, Fs, ROOT_INODE};

use self::model::{FileState, LEDGER, LEDGER_LEN, LEDGER_MAGIC, Model, NOISE, NOISE_SEED, Step};
use crate::qemu::{Vm, Vmm};
use crate::{Arch, Options, build_kernel, build_program, root};

const SECTOR: usize = 512;
const LOG_MAGIC: u64 = 0x6a_7366_7773_6872;
const LOG_FLUSH: u64 = 1;
const LOG_DISCARD: u64 = 4;

/// Reads a log of writes in the format of Linux's `dm-log-writes`, which
/// is what QEMU's `blklogwrites` produces: a sector with a header, then
/// per request a sector with where, how long and what kind, followed by
/// the data of a write. The file is not trusted to be whole.
pub fn parse_log(log: &[u8]) -> Result<Vec<Op>, String> {
    let word = |at: usize| -> Result<u64, String> {
        log.get(at..at + 8)
            .map(|b| u64::from_le_bytes(b.try_into().expect("eight bytes")))
            .ok_or_else(|| format!("the log ends at byte {}, inside a header", log.len()))
    };
    if word(0)? != LOG_MAGIC {
        return Err("the log does not start with the magic of a write log".into());
    }
    if word(8)? != 1 {
        return Err(format!("the log is of version {}", word(8)?));
    }
    let entries = word(16)?;
    let unit = word(24)? as u32 as usize;
    if unit != SECTOR {
        return Err(format!("the log counts in sectors of {unit} bytes"));
    }
    let mut ops = Vec::new();
    let mut at = unit;
    for n in 0..entries {
        let (sector, count, flags) = (word(at)?, word(at + 8)?, word(at + 16)?);
        at += unit;
        if flags & LOG_FLUSH != 0 && count == 0 {
            ops.push(Op::Flush);
        } else if flags & LOG_DISCARD != 0 {
            ops.push(Op::Discard { sector, count });
        } else {
            let len = usize::try_from(count)
                .ok()
                .and_then(|c| c.checked_mul(unit))
                .filter(|len| *len <= log.len() - at.min(log.len()))
                .ok_or_else(|| format!("entry {n} of the log has {count} sectors and no room"))?;
            ops.push(Op::Write {
                sector,
                data: log[at..at + len].to_vec(),
            });
            at += len;
            // A write that also asks for a flush.
            if flags & LOG_FLUSH != 0 {
                ops.push(Op::Flush);
            }
        }
    }
    Ok(ops)
}

/// The disk after every entry of the log, and which of its sectors a
/// discard left without defined contents.
fn replay(base: &[u8], ops: &[Op]) -> Result<(Vec<u8>, Vec<bool>), String> {
    let mut image = base.to_vec();
    let mut undefined = vec![false; base.len() / SECTOR];
    for (n, op) in ops.iter().enumerate() {
        let (sector, len, data) = match op {
            Op::Write { sector, data } => (*sector, data.len(), Some(data)),
            Op::Discard { sector, count } => (*sector, *count as usize * SECTOR, None),
            Op::Flush | Op::Mark(_) => continue,
        };
        let at = usize::try_from(sector)
            .ok()
            .and_then(|s| s.checked_mul(SECTOR))
            .filter(|at| at.checked_add(len).is_some_and(|end| end <= image.len()))
            .ok_or_else(|| format!("entry {n} of the log is outside the disk"))?;
        match data {
            Some(data) => image[at..at + len].copy_from_slice(data),
            None => image[at..at + len].fill(0),
        }
        undefined[at / SECTOR..(at + len) / SECTOR].fill(data.is_none());
    }
    Ok((image, undefined))
}

fn mount(image: Vec<u8>) -> Result<Fs, String> {
    let disk: Arc<dyn BlockDevice> = Arc::new(MemDisk::from_bytes(image));
    Fs::mount(disk).map_err(|e| format!("it does not mount: {e:?}"))
}

fn work(fs: &mut Fs) -> Result<u32, String> {
    match fs.lookup(ROOT_INODE, b"work") {
        Ok(Some((ino, _))) => Ok(ino),
        other => Err(format!("looking for /work: {other:?}")),
    }
}

/// Adds to the log, after each write of the ledger block, the step number
/// that write carries.
fn mark(ops: Vec<Op>, ledger_sector: u64) -> Vec<Op> {
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        let promised = match &op {
            Op::Write { sector, data } if *sector <= ledger_sector => {
                let at = (ledger_sector - sector) as usize * SECTOR;
                data.get(at..at + 16)
                    .filter(|b| b[..8] == LEDGER_MAGIC)
                    .map(|b| u64::from_le_bytes(b[8..].try_into().expect("eight bytes")))
                    // The ledger starts at zero, written before anything
                    // was synced: that one promises nothing.
                    .filter(|step| *step > 0)
            }
            _ => None,
        };
        out.push(op);
        if let Some(step) = promised {
            out.push(Op::Mark(step));
        }
    }
    out
}

fn contents(fs: &mut Fs, ino: u32) -> Result<Vec<u8>, String> {
    let inode = fs.getattr(ino).map_err(|e| format!("inode {ino}: {e:?}"))?;
    let mut data = vec![0; inode.size as usize];
    let mut done = 0;
    while done < data.len() {
        match fs.read(ino, done as u64, &mut data[done..]) {
            Ok(0) => return Err(format!("inode {ino} ends at {done} of {}", data.len())),
            Ok(n) => done += n,
            Err(e) => return Err(format!("reading inode {ino} at {done}: {e:?}")),
        }
    }
    Ok(data)
}

fn stream(seed: u64, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    model::fill(seed, 0, &mut data);
    data
}

fn holds(data: &[u8], state: FileState) -> bool {
    data.len() as u64 == state.len && data == stream(state.seed, data.len())
}

/// Whether what `/work` holds is what `done` steps left, with step
/// `done + 1` anywhere between not started and finished when `flying`.
/// After an `orderly` shutdown what was never synced is there too.
fn compare(fs: &mut Fs, seed: u64, done: u64, flying: bool, orderly: bool) -> Result<(), String> {
    let mut before = Model::new(seed);
    for n in 1..=done {
        let (step, noise) = before.step(n);
        before.apply(&step, noise);
    }
    let mut after = before.clone();
    let step = flying.then(|| {
        let (step, noise) = before.step(done + 1);
        after.apply(&step, noise);
        step
    });
    let dir = work(fs)?;
    let mut found = BTreeSet::new();
    let mut cookie = 0;
    loop {
        let entries = fs
            .readdir(dir, cookie, 64)
            .map_err(|e| format!("listing /work: {e:?}"))?;
        let Some(last) = entries.last() else { break };
        cookie = last.next;
        for entry in entries {
            found.insert((String::from_utf8_lossy(&entry.name).into_owned(), entry.ino));
        }
    }
    let ino_of = |name: &str| found.iter().find(|(n, _)| n == name).map(|(_, ino)| *ino);
    let after_what = if flying {
        format!(
            "with {done} steps promised and step {} ({step:?}) in flight",
            done + 1
        )
    } else {
        format!("after all {done} steps")
    };

    let Some(ledger) = ino_of(LEDGER) else {
        return Err(format!("the ledger is gone {after_what}"));
    };
    if contents(fs, ledger)?.len() != LEDGER_LEN {
        return Err(format!("the ledger changed size {after_what}"));
    }
    let Some(noise) = ino_of(NOISE) else {
        return Err(format!("the noise file is gone {after_what}"));
    };
    let noise = contents(fs, noise)?;
    // Never synced: any length up to what was written, but nothing that
    // was not written.
    if noise.len() as u64 > after.noise || noise != stream(NOISE_SEED, noise.len()) {
        return Err(format!(
            "the noise file has {} bytes that are not the start of its stream ({} written) {after_what}",
            noise.len(),
            after.noise
        ));
    }
    if orderly && noise.len() as u64 != after.noise {
        return Err(format!(
            "the noise file has {} of its {} bytes after an orderly shutdown",
            noise.len(),
            after.noise
        ));
    }

    let mut names: BTreeSet<String> = before.files.keys().cloned().collect();
    names.extend(after.files.keys().cloned());
    for (name, _) in &found {
        if name != LEDGER && name != NOISE && !names.contains(name) {
            return Err(format!("/work/{name} should not exist {after_what}"));
        }
    }
    for name in &names {
        let data = match ino_of(name) {
            Some(ino) => Some(contents(fs, ino)?),
            None => None,
        };
        let (old, new) = (before.files.get(name), after.files.get(name));
        let exact = |state: Option<&FileState>| match (&data, state) {
            (None, None) => true,
            (Some(data), Some(state)) => holds(data, *state),
            _ => false,
        };
        let between = match (&step, &data, old, new) {
            _ if exact(old) || exact(new) => true,
            // Growing: the file is the start of its stream, as long as
            // the writes that reached the disk made it.
            (Some(Step::Create { .. }), Some(data), None, Some(new)) => {
                data.len() as u64 <= new.len && *data == stream(new.seed, data.len())
            }
            (Some(Step::Append { .. }), Some(data), Some(old), Some(new)) => {
                (old.len..=new.len).contains(&(data.len() as u64))
                    && *data == stream(new.seed, data.len())
            }
            // Written over: each sector is the old one or the new one.
            (Some(Step::Rewrite { .. }), Some(data), Some(old), Some(new)) => {
                let (a, b) = (stream(old.seed, data.len()), stream(new.seed, data.len()));
                data.len() as u64 == old.len
                    && (0..data.len()).step_by(SECTOR).all(|at| {
                        let end = (at + SECTOR).min(data.len());
                        data[at..end] == a[at..end] || data[at..end] == b[at..end]
                    })
            }
            _ => false,
        };
        if !between {
            return Err(format!(
                "/work/{name} {} {after_what}; before the step it was {old:?}, after it {new:?}",
                match &data {
                    None => "is missing".to_string(),
                    Some(data) => format!("has {} bytes that are neither", data.len()),
                }
            ));
        }
    }
    // A rename is one name or the other.
    if let Some(Step::Rename { from, to }) = &step {
        if ino_of(from).is_some() == ino_of(to).is_some() {
            return Err(format!(
                "/work/{from} and /work/{to} are both there or both missing {after_what}"
            ));
        }
    }
    Ok(())
}

/// Builds the disk the VM boots from: the program and an empty `/work`.
fn image(path: &Path, program: &Path, mib: u64) -> Result<(), String> {
    let staging = path.with_extension("root");
    let io = |e: std::io::Error| format!("{}: {e}", staging.display());
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(staging.join("bin")).map_err(io)?;
    std::fs::create_dir_all(staging.join("work")).map_err(io)?;
    std::fs::copy(program, staging.join("bin/powercut")).map_err(io)?;
    let built = burrow::build(
        path,
        &burrow::Build {
            size: Some(mib << 20),
            from: Some(staging.clone()),
            label: "powercut".into(),
            uuid: Some([0x70; 16]),
            time: Some(1_750_000_000),
            ..burrow::Build::default()
        },
    );
    let _ = std::fs::remove_dir_all(&staging);
    built.map(|_| ())
}

fn number(o: &Options, at: usize, default: u64) -> Result<u64, String> {
    o.rest.get(at).map_or(Ok(default), |a| {
        a.parse().map_err(|e| format!("{a:?} is not a number: {e}"))
    })
}

/// Runs the workload on `arch` and checks every disk a cut could have
/// left. `Ok` is a line about what was explored; `Err` is what went wrong,
/// with the log around the cut when a disk was rejected.
pub fn trial(o: &Options, arch: Arch, steps: u64, seed: u64) -> Result<String, String> {
    let kernel = build_kernel(arch, o.release)?;
    let program = build_program(arch, "powercut")?.expect("a Rust program always builds");
    let dir = root().join("target").join("xtask");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let disk = dir.join(format!("{}-powercut.img", arch.name()));
    let log = disk.with_extension("log");
    // The binary takes a few megabytes; the rest is the workload's.
    image(&disk, &program, 32)?;
    std::fs::write(&log, []).map_err(|e| format!("{}: {e}", log.display()))?;
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let base = read(&disk)?;

    let argv = [
        "/bin/powercut".to_string(),
        "/work".to_string(),
        steps.to_string(),
        seed.to_string(),
    ];
    let disks = [disk.clone()];
    // QEMU keeps the record with blklogwrites, Spark with --disk-log.
    let vmm = match o.vmm {
        Some(crate::qemu::VmmKind::Spark) => Vmm::choose(o.vmm, arch, true)?,
        _ => Vmm::Qemu,
    };
    let vm = Vm {
        arch,
        vmm: &vmm,
        kernel: &kernel,
        payload: None,
        disks: &disks,
        log_writes: Some(&log),
        fault: "",
        net: None,
        smp: o.smp,
        mem_mib: o.mem_mib,
        append: &o.append,
        args: &argv,
        gdb: false,
        control: None,
        mounts: &[],
        shares: &[],
    };
    let limit = if o.timeout_secs > 0 {
        o.timeout_secs
    } else if arch == Arch::host() {
        120
    } else {
        900
    };
    let out = vm.boot(Some(Duration::from_secs(limit)), |_| {});
    let files = (read(&disk), read(&log));
    let _ = std::fs::remove_file(&disk);
    let _ = std::fs::remove_file(&log);
    let out = out?;
    let want = format!("powercut: ok, {steps} steps");
    if out.timed_out || out.guest_exit != Some(0) || !out.console.iter().any(|l| l.contains(&want))
    {
        let mut why = format!(
            "the workload did not finish (exit {:?}, {:.0} s)",
            out.guest_exit,
            out.elapsed.as_secs_f64()
        );
        for line in &out.console {
            why.push_str("\n    | ");
            why.push_str(line);
        }
        return Err(why);
    }
    let (left, record) = (files.0?, files.1?);

    let ops = parse_log(&record)?;
    // The record is only worth exploring if it is the whole story.
    let (last, undefined) = replay(&base, &ops)?;
    if left.len() != last.len() {
        return Err("the disk changed size".into());
    }
    if let Some(sector) = (0..undefined.len()).find(|&s| {
        !undefined[s] && last[s * SECTOR..(s + 1) * SECTOR] != left[s * SECTOR..(s + 1) * SECTOR]
    }) {
        return Err(format!(
            "the log of {} entries does not explain sector {sector} of the disk the VM left",
            ops.len()
        ));
    }
    let mut fs = mount(last)?;
    fs.check()
        .map_err(|e| format!("the disk the VM left: {e:?}"))?;
    compare(&mut fs, seed, steps, false, true).map_err(|e| format!("the disk the VM left: {e}"))?;
    let dir = work(&mut fs)?;
    let ledger = match fs.lookup(dir, LEDGER.as_bytes()) {
        Ok(Some((ino, _))) => ino,
        other => return Err(format!("looking for the ledger: {other:?}")),
    };
    let ledger_sector = match fs.extents(ledger).as_deref() {
        Ok([(0, block, 1)]) => block * (BLOCK / SECTOR) as u64,
        other => return Err(format!("the ledger is not one block: {other:?}")),
    };
    drop(fs);

    let ops = mark(ops, ledger_sector);
    let count = |f: fn(&Op) -> bool| ops.iter().filter(|op| f(op)).count();
    let promises = count(|op| matches!(op, Op::Mark(_)));
    if promises < steps as usize {
        return Err(format!(
            "the log has {promises} writes of the ledger for {steps} steps"
        ));
    }
    let policy = Policy {
        exhaustive: 4,
        samples: 6,
        torn: 2,
        seed,
    };
    let start = Instant::now();
    let stats = explore(&base, &ops, &policy, |crash, disk| {
        let promised = crash.marks.last().copied();
        let mut fs = Fs::mount(Arc::new(disk) as Arc<dyn BlockDevice>)
            .map_err(|e| format!("it does not mount: {e:?}"))?;
        fs.check().map_err(|e| format!("the check fails: {e:?}"))?;
        match promised {
            // Before the first promise the program was still setting up.
            None => Ok(()),
            Some(done) if done == steps => compare(&mut fs, seed, done, false, false),
            Some(done) => compare(&mut fs, seed, done, true, false),
        }
    })
    .map_err(|failure| report(&failure, &ops))?;
    Ok(format!(
        "{steps} steps, {} writes, {} flushes, {} discards; {} disks at {} instants hold what was promised ({:.0} s)",
        count(|op| matches!(op, Op::Write { .. })),
        count(|op| matches!(op, Op::Flush)),
        count(|op| matches!(op, Op::Discard { .. })),
        stats.states,
        stats.points,
        start.elapsed().as_secs_f64()
    ))
}

/// `cargo xtask powercut [STEPS [SEED]]`.
pub fn run(o: &Options) -> Result<u8, String> {
    let [arch] = o.archs[..] else {
        return Err("powercut takes one architecture".into());
    };
    let (steps, seed) = (number(o, 0, 400)?, number(o, 1, 1)?);
    match trial(o, arch, steps, seed) {
        Ok(summary) => {
            println!("{}: {summary}", arch.name());
            Ok(0)
        }
        Err(why) => {
            println!("{}: {why}", arch.name());
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(sector: u64, count: u64, flags: u64, data: &[u8]) -> Vec<u8> {
        let mut e = vec![0; SECTOR];
        e[..8].copy_from_slice(&sector.to_le_bytes());
        e[8..16].copy_from_slice(&count.to_le_bytes());
        e[16..24].copy_from_slice(&flags.to_le_bytes());
        e.extend_from_slice(data);
        e
    }

    fn log(entries: u64, body: &[Vec<u8>]) -> Vec<u8> {
        let mut l = vec![0; SECTOR];
        l[..8].copy_from_slice(&LOG_MAGIC.to_le_bytes());
        l[8..16].copy_from_slice(&1u64.to_le_bytes());
        l[16..24].copy_from_slice(&entries.to_le_bytes());
        l[24..28].copy_from_slice(&512u32.to_le_bytes());
        for e in body {
            l.extend_from_slice(e);
        }
        l
    }

    #[test]
    fn a_log_is_read_entry_by_entry() {
        let l = log(
            3,
            &[
                entry(8, 2, 0, &[7; 1024]),
                entry(0, 0, LOG_FLUSH, &[]),
                entry(16, 4, LOG_DISCARD, &[]),
            ],
        );
        assert_eq!(
            parse_log(&l).unwrap(),
            vec![
                Op::Write {
                    sector: 8,
                    data: vec![7; 1024]
                },
                Op::Flush,
                Op::Discard {
                    sector: 16,
                    count: 4
                },
            ]
        );
    }

    #[test]
    fn a_log_that_was_cut_or_lies_is_an_error() {
        let whole = log(1, &[entry(8, 2, 0, &[7; 1024])]);
        for len in 0..whole.len() {
            assert!(parse_log(&whole[..len]).is_err(), "cut at {len}");
        }
        // More sectors than the file could hold, and than memory could.
        for count in [3, u64::MAX, u64::MAX / 512 + 1] {
            let l = log(1, &[entry(8, count, 0, &[7; 1024])]);
            assert!(parse_log(&l).is_err(), "{count} sectors");
        }
        // More entries than there are.
        assert!(parse_log(&log(2, &[entry(8, 2, 0, &[7; 1024])])).is_err());
        let mut other = whole.clone();
        other[0] ^= 1;
        assert!(parse_log(&other).is_err());
    }

    #[test]
    fn a_write_of_the_ledger_becomes_a_promise() {
        let mut block = vec![0; 4096];
        block[512..520].copy_from_slice(&LEDGER_MAGIC);
        block[520..528].copy_from_slice(&41u64.to_le_bytes());
        let ops = vec![
            Op::Write {
                sector: 99,
                data: block.clone(),
            },
            Op::Flush,
            Op::Write {
                sector: 101,
                data: block,
            },
        ];
        let marked = mark(ops, 100);
        assert_eq!(marked.len(), 4);
        assert_eq!(marked[1], Op::Mark(41));
    }
}

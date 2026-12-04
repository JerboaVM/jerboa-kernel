//! Tests that need the real device: run at boot when the command line asks.
//!
//! The logic of the queue and of the file system is tested on the host;
//! what only a VM can show is that the driver and the device agree, that
//! interrupts arrive, and that several CPUs can use the device at once.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use jk_core::block::{BlockDevice, IoError, SECTOR};

use super::blk::Disk;
use crate::sched::wait::WaitQueue;
use alloc::format;

use crate::{klog, sched};

/// Bytes that depend on where they are and on a seed, so that a block read
/// from the wrong place or from an older write is noticed.
fn fill(buf: &mut [u8], sector: u64, seed: u64) {
    for (i, chunk) in buf.chunks_mut(8).enumerate() {
        let mut x =
            (sector * SECTOR as u64 + i as u64 * 8) ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^= x >> 33;
        chunk.copy_from_slice(&x.to_le_bytes()[..chunk.len()]);
    }
}

fn round_trip(disk: &Disk, sector: u64, len: usize, seed: u64) -> Result<(), String> {
    let mut wrote = vec![0u8; len];
    fill(&mut wrote, sector, seed);
    disk.write(sector, &wrote)
        .map_err(|e| format!("write of {len} bytes at sector {sector}: {e:?}"))?;
    let mut read = vec![0u8; len];
    disk.read(sector, &mut read)
        .map_err(|e| format!("read of {len} bytes at sector {sector}: {e:?}"))?;
    if read != wrote {
        let at = read
            .iter()
            .zip(&wrote)
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        return Err(format!(
            "{len} bytes at sector {sector} differ from byte {at} on"
        ));
    }
    Ok(())
}

fn run(disk: &Arc<Disk>) -> Result<(), String> {
    let sectors = BlockDevice::sectors(&**disk);
    if sectors < 4096 {
        return Err(format!(
            "the disk has {sectors} sectors; the test needs 4096"
        ));
    }
    // One sector, a request larger than one piece of the copy path, and
    // the last sector of the disk.
    round_trip(disk, 0, SECTOR, 1)?;
    round_trip(disk, 8, 300 * 1024, 2)?;
    round_trip(disk, sectors - 1, SECTOR, 3)?;
    disk.flush().map_err(|e| format!("flush: {e:?}"))?;

    // The edges are refused here, before the device sees them.
    let mut sector = [0u8; SECTOR];
    for (what, result) in [
        ("a read past the end", disk.read(sectors, &mut sector)),
        (
            "a read that crosses the end",
            disk.read(sectors - 1, &mut [0u8; 2 * SECTOR]),
        ),
        (
            "a read of half a sector",
            disk.read(0, &mut sector[..SECTOR / 2]),
        ),
        ("a write past the end", disk.write(sectors, &sector)),
    ] {
        if result != Err(IoError::OutOfRange) {
            return Err(format!("{what} gave {result:?}"));
        }
    }

    // Several threads at once, each on its own part of the disk: every
    // request must come back to the thread that made it.
    const THREADS: usize = 4;
    const ROUNDS: u64 = 200;
    let left = Arc::new(AtomicUsize::new(THREADS));
    let failures = Arc::new(jk_hal::sync::SpinLock::new(Vec::new()));
    let finished = Arc::new(WaitQueue::new());
    for t in 0..THREADS {
        let (disk, left, failures, finished) = (
            disk.clone(),
            left.clone(),
            failures.clone(),
            finished.clone(),
        );
        let started = sched::spawn(
            sched::Spawn {
                name: "selftest-io",
                process: None,
                tls: None,
                inherit: false,
            },
            move || {
                let base = 1024 + t as u64 * 512;
                for round in 0..ROUNDS {
                    let sector = base + round * 7 % 448;
                    let len = SECTOR * (1 + (round as usize * 5 + t) % 64);
                    if let Err(e) = round_trip(&disk, sector, len, round << 8 | t as u64) {
                        failures
                            .lock()
                            .push(format!("thread {t}, round {round}: {e}"));
                        break;
                    }
                    if round % 50 == 49 {
                        if let Err(e) = disk.flush() {
                            failures.lock().push(format!("thread {t}: flush: {e:?}"));
                        }
                    }
                }
                left.fetch_sub(1, Ordering::AcqRel);
                finished.wake_all();
            },
        );
        if started.is_none() {
            return Err("no memory for the test threads".into());
        }
    }
    finished.wait_until(|| left.load(Ordering::Acquire) == 0);
    if let Some(first) = failures.lock().first() {
        return Err(first.clone());
    }

    if disk.can_discard() {
        disk.discard(2048, 1024)
            .map_err(|e| format!("discard: {e:?}"))?;
        // What a discarded range reads as is not promised; that it can be
        // written again is.
        round_trip(disk, 2048, 64 * 1024, 4)?;
    }
    // What was written first is still there after everything else.
    let mut read = vec![0u8; SECTOR];
    let mut wrote = vec![0u8; SECTOR];
    fill(&mut wrote, 0, 1);
    disk.read(0, &mut read)
        .map_err(|e| format!("read of sector 0: {e:?}"))?;
    if read != wrote {
        return Err("sector 0 changed under writes to other sectors".into());
    }
    disk.flush().map_err(|e| format!("flush: {e:?}"))
}

/// Exercises the last disk of the machine and returns the exit status.
pub fn disk() -> i32 {
    let Some(disk) = super::disks().last() else {
        klog!("selftest disk: FAIL: the machine has no disk");
        return 1;
    };
    match run(disk) {
        Ok(()) => {
            klog!(
                "selftest disk: ok ({} sectors, discard {})",
                BlockDevice::sectors(&**disk),
                if disk.can_discard() { "yes" } else { "no" }
            );
            0
        }
        Err(e) => {
            klog!("selftest disk: FAIL: {e}");
            1
        }
    }
}

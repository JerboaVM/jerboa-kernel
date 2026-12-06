//! Free page reporting over virtio-balloon (VIRTIO 1.2, section 5.5.6.7):
//! the kernel tells the host which blocks of memory are free, and the host
//! drops what is behind them until the guest touches them again. A VM that
//! freed memory gives it back to the machine it runs on, without the host
//! deciding anything.
//!
//! The balloon itself, memory the host asks for, is not driven: the
//! device's inflate and deflate queues are set up because the device
//! wants them, and stay empty. Statistics are not offered.
//!
//! Every so often a thread looks for free blocks of 2 MiB or more that
//! were not reported, takes them out of the allocator, hands them to the
//! device, and puts them back marked reported once the device is done.
//! The allocator hands out reported memory last (`jk_core::buddy`).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use jk_core::virtq::Seg;
use jk_hal::addr::{PAGE_SIZE, PhysAddr};
use jk_hal::sync::{Once, SpinLock};

use super::pci::{Bus, Function};
use super::virtio::{Device, Error, Notifier, Vq};
use crate::klog;
use crate::mm::frames;
use crate::sched::{self, wait::WaitQueue};

/// `VIRTIO_BALLOON_F_REPORTING`.
const F_PAGE_REPORTING: u64 = 1 << 5;
/// The reporting queue's index: after inflate, deflate and statistics,
/// with no free page hinting, on QEMU and on Spark alike.
const REPORTING_QUEUE: u16 = 3;
/// Blocks reported in one request, as Linux does.
const BATCH: u16 = 32;
/// The smallest block reported: 2 MiB, the contract's unit and what a host
/// backs with one large page.
const MIN_ORDER: usize = 21 - PAGE_SIZE.trailing_zeros() as usize;
/// How long freed memory waits before it is reported: memory freed and
/// taken again at once (a program's arena, the page cache) is not worth
/// a round trip to the host.
const DELAY_NS: u64 = 2_000_000_000;
/// How long the device has to give a request back. It answers in
/// microseconds; this is for the one that never does.
const ANSWER_NS: u64 = 5_000_000_000;

struct Balloon {
    reporting: SpinLock<Vq>,
    notifier: Notifier,
    answered: WaitQueue,
    /// Kept for as long as the device lives: dropping the queues would
    /// give their memory back while the device may still read it.
    _idle: [Vq; 2],
}

static BALLOON: Once<Arc<Balloon>> = Once::new();
/// Bytes reported to the host, counted again each time a block is.
static REPORTED: AtomicU64 = AtomicU64::new(0);

/// Starts free page reporting on the balloon `function`. A device that
/// does not offer reporting is left alone.
pub fn start(bus: &'static Bus, function: Function) -> Result<(), Error> {
    if BALLOON.get().is_some() {
        return Err(Error::Features);
    }
    let mut dev = Device::open(bus, &function)?;
    dev.negotiate(0, F_PAGE_REPORTING)?;
    let (inflate, _) = dev.queue(0, 2)?;
    let (deflate, _) = dev.queue(1, 2)?;
    let (reporting, irq) = dev.queue(REPORTING_QUEUE, BATCH)?;
    let balloon = Arc::new(Balloon {
        notifier: reporting.notifier(),
        reporting: SpinLock::new(reporting),
        answered: WaitQueue::new(),
        _idle: [inflate, deflate],
    });
    let handler = balloon.clone();
    dev.listen(irq, Arc::new(move || handler.answered.wake_all()));
    dev.start();
    let started = sched::spawn(
        sched::Spawn {
            name: "reporter",
            process: None,
            tls: None,
            inherit: false,
        },
        {
            let balloon = balloon.clone();
            move || balloon.run()
        },
    );
    if started.is_none() {
        klog!("no memory for the reporter thread: free memory is not given back to the host");
        return Err(Error::NoMemory);
    }
    BALLOON.call_once(|| balloon);
    Ok(())
}

/// Bytes reported to the host so far; `None` without the device.
pub fn reported() -> Option<u64> {
    BALLOON.get().map(|_| REPORTED.load(Ordering::Relaxed))
}

impl Balloon {
    fn run(&self) {
        loop {
            let now = jk_hal::time::now_ns();
            sched::wait::sleep_until(now + DELAY_NS, false);
            while frames::unreported_blocks(MIN_ORDER) > 0 {
                // A block out for reporting is nobody's to allocate: one
                // request takes at most half of what is free, so a program
                // that allocates meanwhile still finds the other half.
                let (total, used) = frames::usage();
                let mut budget = (total - used) / 2;
                let mut blocks: Vec<(PhysAddr, usize)> = Vec::with_capacity(BATCH.into());
                while blocks.len() < BATCH.into() && budget >= 1 << MIN_ORDER {
                    match frames::take_unreported(MIN_ORDER) {
                        Some((pa, order)) if 1 << order > budget => {
                            frames::put_unreported(pa, order);
                            break;
                        }
                        Some((pa, order)) => {
                            budget -= 1 << order;
                            blocks.push((pa, order));
                        }
                        None => break,
                    }
                }
                if blocks.is_empty() {
                    break;
                }
                if !self.report(&blocks) {
                    // The device kept the request. It may still drop the
                    // memory behind those blocks at any time, so they are
                    // never handed out again: losing them is safe, using
                    // them is not.
                    let lost: usize = blocks.iter().map(|&(_, o)| PAGE_SIZE << o).sum();
                    klog!(
                        "memory balloon: the device did not answer; {} MiB are set aside and reporting stops",
                        lost >> 20
                    );
                    return;
                }
                for &(pa, order) in &blocks {
                    frames::put_reported(pa, order);
                    REPORTED.fetch_add((PAGE_SIZE << order) as u64, Ordering::Relaxed);
                }
            }
        }
    }

    /// Hands `blocks` to the device and waits until it gives them back.
    /// `false` if it does not, or breaks the queue.
    fn report(&self, blocks: &[(PhysAddr, usize)]) -> bool {
        let segs: Vec<Seg> = blocks
            .iter()
            .map(|&(pa, order)| Seg {
                addr: pa.0,
                len: (PAGE_SIZE << order) as u32,
                write: true,
            })
            .collect();
        let notify = {
            let mut vq = self.reporting.lock();
            if vq.queue.add(&segs).is_err() {
                return false;
            }
            vq.queue.needs_notify()
        };
        if notify {
            self.notifier.notify();
        }
        let mut done = false;
        let mut broken = false;
        let deadline = jk_hal::time::now_ns() + ANSWER_NS;
        self.answered.wait(Some(deadline), false, || {
            let mut vq = self.reporting.lock();
            loop {
                match vq.queue.pop() {
                    Ok(Some(_)) => done = true,
                    Ok(None) if !done && vq.queue.arm() => {}
                    Ok(None) => break,
                    Err(_) => {
                        broken = true;
                        break;
                    }
                }
            }
            done || broken
        });
        done && !broken
    }
}

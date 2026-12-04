//! The vDSO: reading the clock without entering the kernel.
//!
//! Two pages go into every program, next to each other. The first holds
//! what the clock needs (the counter at boot, the length of a tick, the
//! wall-clock offset) and is shared with the kernel, which updates it when
//! the wall clock is set. The second is a small ELF shared object whose
//! functions read the counter and that page. C libraries and the Go
//! runtime find the object through `AT_SYSINFO_EHDR` and call it instead
//! of `clock_gettime` and `gettimeofday`. It also holds the code a signal
//! handler returns through.
//!
//! The image is built at boot by `jk_core::vdso` around the machine code
//! of the hardware layer. Both pages are the same frames in every address
//! space.

use alloc::vec::Vec;

use jk_core::abi::errno::Errno;
use jk_core::vdso::{self, Symbol, TEXT_OFFSET};
use jk_hal::addr::PAGE_SIZE;
use jk_hal::sync::Once;
use jk_hal::vdso::{DATA_BELOW_TEXT, DATA_COUNTER_BASE, DATA_NS_PER_TICK, DATA_REALTIME_OFFSET};

use crate::mm::frames::Frame;
use crate::mm::{AddressSpace, Backing, Perm, Place};

struct Pages {
    data: Frame,
    image: Frame,
    /// Offset in the image of the code a signal handler returns through.
    sigreturn: usize,
}

static PAGES: Once<Pages> = Once::new();

/// Where the vDSO is in an address space.
#[derive(Clone, Copy)]
pub struct Mapped {
    /// The ELF header, for `AT_SYSINFO_EHDR`.
    pub image: usize,
    /// Where a signal handler without a restorer returns to.
    pub sigreturn: usize,
}

/// Builds the two pages. Called once at boot, after the clock is set up.
pub fn init() {
    // The code finds its data by distance: one page and the code's offset.
    assert_eq!(
        DATA_BELOW_TEXT,
        PAGE_SIZE + TEXT_OFFSET,
        "the vDSO code and its image disagree on where the data page is"
    );
    let code = jk_hal::vdso::code();
    let symbols: Vec<Symbol> = code
        .symbols
        .iter()
        .map(|&(name, offset, size)| Symbol { name, offset, size })
        .collect();
    let image = vdso::build(code.machine, code.version, code.text, &symbols)
        .expect("the vDSO does not fit in its page");
    let (Some(data_frame), Some(image_frame)) = (Frame::alloc(), Frame::alloc()) else {
        panic!("no memory for the vDSO");
    };
    jk_hal::frame::write(image_frame.addr(), 0, &image);
    let (base, ns_per_tick) = jk_hal::vdso::clock();
    jk_hal::frame::store_u64(data_frame.addr(), DATA_COUNTER_BASE, base);
    jk_hal::frame::store_u64(data_frame.addr(), DATA_NS_PER_TICK, ns_per_tick);
    jk_hal::frame::store_u64(
        data_frame.addr(),
        DATA_REALTIME_OFFSET,
        crate::time::realtime_offset(),
    );
    PAGES.call_once(|| Pages {
        data: data_frame,
        image: image_frame,
        sigreturn: TEXT_OFFSET + code.sigreturn,
    });
}

/// Tells the vDSO that the wall clock changed.
pub fn set_realtime_offset(offset_ns: u64) {
    if let Some(pages) = PAGES.get() {
        jk_hal::frame::store_u64(pages.data.addr(), DATA_REALTIME_OFFSET, offset_ns);
    }
}

/// Maps the vDSO into `space`.
pub fn map(space: &AddressSpace) -> Result<Mapped, Errno> {
    let pages = PAGES.get().ok_or(Errno::ENOMEM)?;
    // Find room for both pages together, then put each in its place.
    let at = space.map(Place::Any, 2 * PAGE_SIZE, Perm::R, Backing::Anonymous)?;
    space.map(
        Place::Fixed(at),
        PAGE_SIZE,
        Perm::R,
        Backing::Shared(pages.data.addr()),
    )?;
    space.map(
        Place::Fixed(at + PAGE_SIZE),
        PAGE_SIZE,
        Perm::RX,
        Backing::Shared(pages.image.addr()),
    )?;
    Ok(Mapped {
        image: at + PAGE_SIZE,
        sigreturn: at + PAGE_SIZE + pages.sigreturn,
    })
}

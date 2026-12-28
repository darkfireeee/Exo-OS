use core::ptr::NonNull;

use spin::Mutex;
use virtio_drivers::{BufferDirection, Hal, PhysAddr, PAGE_SIZE};

use crate::REGION_BYTES;

// What the kernel does for this driver. The linker finds these functions: their addresses are part of the code, that the kernel
// watches and repairs. In a variable, a single damaged bit would have taken the disk away.
extern "Rust" {
    /// Clean memory that the device reaches: its address for the device, and for the kernel.
    fn exo_virtio_dma_alloc(pages: usize) -> Option<(PhysAddr, NonNull<u8>)>;
    /// Gives it back. The device does not use it any more.
    fn exo_virtio_dma_dealloc(paddr: PhysAddr, vaddr: NonNull<u8>, pages: usize) -> bool;
    /// The registers of a device, that the caller owns.
    fn exo_virtio_mmio(paddr: PhysAddr, size: usize) -> Option<NonNull<u8>>;
    /// The address for the device of memory that `exo_virtio_dma_alloc` has given.
    fn exo_virtio_phys_of(vaddr: usize) -> Option<PhysAddr>;
}

fn take_pages(pages: usize) -> Option<(PhysAddr, NonNull<u8>)> {
    // SAFETY: provided by the kernel with this exact signature.
    unsafe { exo_virtio_dma_alloc(pages) }.filter(|&(paddr, _)| paddr != 0)
}

/// # Safety
/// That is what [`take_pages`] has given, and nobody uses it any more.
unsafe fn give_pages(paddr: PhysAddr, vaddr: NonNull<u8>, pages: usize) -> bool {
    // SAFETY: caller's contract, and provided by the kernel with this exact signature.
    unsafe { exo_virtio_dma_dealloc(paddr, vaddr, pages) }
}

#[derive(Clone, Copy)]
struct BounceRecord {
    paddr: PhysAddr,
    vaddr: NonNull<u8>,
    pages: usize,
    len: usize,
    original: *mut u8,
    direction: BufferDirection,
}

// SAFETY: records are only accessed while held inside BOUNCE_TABLE's spinlock.
unsafe impl Send for BounceRecord {}

const MAX_BOUNCE_RECORDS: usize = 128;

static BOUNCE_TABLE: Mutex<[Option<BounceRecord>; MAX_BOUNCE_RECORDS]> =
    Mutex::new([None; MAX_BOUNCE_RECORDS]);

/// Memory that the device reaches, for the bytes of the blocks: it is there from the start, whatever happens to the memory of
/// the machine later. Without memory of its own, a request would lead the device to the address 0.
pub struct Region {
    paddr: PhysAddr,
    vaddr: NonNull<u8>,
    len: usize,
}

// SAFETY: the memory belongs to its `Region` alone.
unsafe impl Send for Region {}

/// Where the regions are, for `share`: their addresses, and that of the device.
static REGIONS: Mutex<[Option<(usize, usize, PhysAddr)>; 4]> = Mutex::new([None; 4]);

impl Region {
    /// `pages`, or as many as there are. They are never given back.
    pub fn new(mut pages: usize) -> Option<Self> {
        while pages != 0 {
            if let Some((paddr, vaddr)) = take_pages(pages) {
                let len = pages * PAGE_SIZE;
                *REGIONS.lock().iter_mut().find(|place| place.is_none())? = Some((vaddr.as_ptr() as usize, len, paddr));
                return Some(Self { paddr, vaddr, len });
            }
            pages /= 2;
        }
        None
    }

    /// Its first bytes, `len` at most.
    pub fn bytes(&mut self, len: usize) -> &mut [u8] {
        debug_assert!(self.paddr != 0);
        // SAFETY: the memory is mapped for good, it is `self.len` bytes long, and only this `Region` has it.
        unsafe { core::slice::from_raw_parts_mut(self.vaddr.as_ptr(), len.min(self.len)) }
    }

    pub fn len(&self) -> usize {
        self.len
    }
}

/// The address for the device of a buffer that is in a region. A damaged entry must not lead the device to the memory of
/// somebody else: the buffer is then copied, as any other one.
fn in_a_region(buffer: *const u8, len: usize) -> Option<PhysAddr> {
    let start = buffer as usize;
    let is_inside = |&&(region, size, _): &&(usize, usize, PhysAddr)| start >= region && start - region <= size && len <= size - (start - region);
    // SAFETY: provided by the kernel with this exact signature.
    let is_right = |&&(region, size, paddr): &&(usize, usize, PhysAddr)| size <= REGION_BYTES && unsafe { exo_virtio_phys_of(region) } == Some(paddr);
    REGIONS.lock().iter().flatten().find(is_inside).filter(is_right).map(|&(region, _, paddr)| paddr + (start - region))
}

pub struct ExoHal;

fn pages_for_len(len: usize) -> Option<usize> {
    len.checked_add(PAGE_SIZE - 1).map(|n| n / PAGE_SIZE)
}

fn insert_bounce(record: BounceRecord) -> bool {
    let mut table = BOUNCE_TABLE.lock();
    if table
        .iter()
        .flatten()
        .any(|existing| existing.paddr == record.paddr)
    {
        return false;
    }
    let Some(slot) = table.iter_mut().find(|slot| slot.is_none()) else {
        return false;
    };
    *slot = Some(record);
    true
}

fn take_bounce(paddr: PhysAddr) -> Option<BounceRecord> {
    let mut table = BOUNCE_TABLE.lock();
    for slot in table.iter_mut() {
        if matches!(slot, Some(record) if record.paddr == paddr) {
            return slot.take();
        }
    }
    None
}

/// The device has forgotten all that it was asked: gives back the pages of the request that nobody will end. They are never copied
/// back, the memory of whoever has asked is somebody else's by now.
pub(crate) fn give_back_shared() {
    let next = || BOUNCE_TABLE.lock().iter_mut().find_map(Option::take);
    while let Some(record) = next() {
        // SAFETY: what `take_pages` has given, that no device uses any more.
        let _ = unsafe { give_pages(record.paddr, record.vaddr, record.pages) };
    }
}

fn should_copy_to_device(direction: BufferDirection) -> bool {
    matches!(
        direction,
        BufferDirection::DriverToDevice | BufferDirection::Both
    )
}

fn should_copy_from_device(direction: BufferDirection) -> bool {
    matches!(
        direction,
        BufferDirection::DeviceToDriver | BufferDirection::Both
    )
}

unsafe impl Hal for ExoHal {
    fn dma_alloc(pages: usize, _direction: BufferDirection) -> (PhysAddr, NonNull<u8>) {
        if pages == 0 {
            return (0, NonNull::dangling());
        }
        take_pages(pages).unwrap_or_else(|| (0, NonNull::dangling()))
    }

    unsafe fn dma_dealloc(paddr: PhysAddr, vaddr: NonNull<u8>, pages: usize) -> i32 {
        // SAFETY: caller's contract.
        if unsafe { give_pages(paddr, vaddr, pages) } {
            0
        } else {
            -1
        }
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        // SAFETY: caller's contract, and provided by the kernel with this exact signature.
        unsafe { exo_virtio_mmio(paddr, size) }
            .expect("exo-virtio-blk HAL rejected MMIO mapping")
    }

    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection) -> PhysAddr {
        let len = unsafe { buffer.as_ref().len() };
        if len == 0 {
            return 0;
        }
        // No copy: the driver has put the bytes there, or takes them from there.
        if let Some(paddr) = in_a_region(buffer.as_ptr() as *const u8, len) {
            return paddr;
        }
        let Some(pages) = pages_for_len(len) else {
            return 0;
        };
        let Some((paddr, vaddr)) = take_pages(pages) else {
            return 0;
        };

        let original = buffer.as_ptr() as *mut u8;
        if should_copy_to_device(direction) {
            unsafe {
                core::ptr::copy_nonoverlapping(original as *const u8, vaddr.as_ptr(), len);
            }
        }

        let record = BounceRecord {
            paddr,
            vaddr,
            pages,
            len,
            original,
            direction,
        };
        if !insert_bounce(record) {
            // SAFETY: nobody else knows it.
            let _ = unsafe { give_pages(paddr, vaddr, pages) };
            return 0;
        }
        paddr
    }

    unsafe fn unshare(paddr: PhysAddr, _buffer: NonNull<[u8]>, _direction: BufferDirection) {
        let Some(record) = take_bounce(paddr) else {
            return;
        };
        if should_copy_from_device(record.direction) {
            unsafe {
                core::ptr::copy_nonoverlapping(record.vaddr.as_ptr(), record.original, record.len);
            }
        }
        // SAFETY: the device is done with it, and its record is gone.
        let _ = unsafe { give_pages(record.paddr, record.vaddr, record.pages) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::alloc::{alloc_zeroed, dealloc, Layout};
    use core::sync::atomic::{AtomicUsize, Ordering};

    static THERE: AtomicUsize = AtomicUsize::new(0);
    /// Both tests use the same tables.
    static ALONE: Mutex<()> = Mutex::new(());

    // What the kernel gives to its locks.
    #[no_mangle]
    extern "Rust" fn exo_spin_lock_wanted(_: *const (), _: spin::GiveBack) -> u64 {
        1
    }

    #[no_mangle]
    extern "Rust" fn exo_spin_lock_released(_: *const ()) {}

    #[no_mangle]
    extern "Rust" fn exo_spin_lock_is_held(_: *const (), _: u64) -> bool {
        true
    }

    fn layout(pages: usize) -> Layout {
        Layout::from_size_align(pages * PAGE_SIZE, PAGE_SIZE).expect("whole pages")
    }

    #[no_mangle]
    extern "Rust" fn exo_virtio_dma_alloc(pages: usize) -> Option<(PhysAddr, NonNull<u8>)> {
        THERE.fetch_add(pages, Ordering::Relaxed);
        // SAFETY: not empty.
        NonNull::new(unsafe { alloc_zeroed(layout(pages)) }).map(|at| (at.as_ptr() as usize, at))
    }

    #[no_mangle]
    extern "Rust" fn exo_virtio_dma_dealloc(_: PhysAddr, at: NonNull<u8>, pages: usize) -> bool {
        THERE.fetch_sub(pages, Ordering::Relaxed);
        // SAFETY: that of `exo_virtio_dma_alloc`.
        unsafe { dealloc(at.as_ptr(), layout(pages)) };
        true
    }

    #[no_mangle]
    extern "Rust" fn exo_virtio_mmio(_: PhysAddr, _: usize) -> Option<NonNull<u8>> {
        None
    }

    #[no_mangle]
    extern "Rust" fn exo_virtio_phys_of(at: usize) -> Option<PhysAddr> {
        Some(at)
    }

    /// A buffer of the driver is not copied, unless one bit has changed in what is known of it: the device never goes elsewhere.
    #[test]
    fn a_damaged_region_leads_the_device_nowhere_else() {
        const PAGES: usize = 4;
        let _alone = ALONE.lock();
        *REGIONS.lock() = [None; 4];
        let mut region = Region::new(PAGES).expect("memory");
        let start = region.bytes(1).as_ptr() as usize;
        let buffer = NonNull::from(&mut region.bytes(100)[..]);
        let good = REGIONS.lock()[0].expect("written down");
        for bit in 0..3 * usize::BITS {
            let (mut at, mut len, mut paddr) = good;
            let which = [&mut at, &mut len, &mut paddr];
            *which.into_iter().nth((bit / usize::BITS) as usize).expect("three") ^= 1 << (bit % usize::BITS);
            REGIONS.lock()[0] = Some((at, len, paddr));
            // SAFETY: the buffer outlives the request.
            let device = unsafe { ExoHal::share(buffer, BufferDirection::DriverToDevice) };
            let is_copied = BOUNCE_TABLE.lock().iter().flatten().any(|record| record.paddr == device);
            assert!(device == start || is_copied, "bit {bit}: {device:#x}");
            // SAFETY: as above.
            unsafe { ExoHal::unshare(device, buffer, BufferDirection::DriverToDevice) };
        }
        *REGIONS.lock() = [None; 4];
        // SAFETY: nobody uses it any more.
        unsafe { give_pages(region.paddr, region.vaddr, PAGES) };
    }

    /// Requests that a fault has cut, one after the other: neither their pages nor their places are lost, and nothing is copied
    /// into the memory of the one that had asked.
    #[test]
    fn requests_that_were_cut_leave_nothing() {
        let _alone = ALONE.lock();
        let mut bytes = [7u8; 100];
        for _ in 0..2 * MAX_BOUNCE_RECORDS {
            let buffer = NonNull::from(&mut bytes[..]);
            // SAFETY: the buffer outlives the request, that ends at once.
            let device = unsafe { ExoHal::share(buffer, BufferDirection::DeviceToDriver) };
            assert!(device != 0 && THERE.load(Ordering::Relaxed) == 1);
            // SAFETY: as above. The device writes its answer, too late.
            unsafe { (device as *mut u8).write_bytes(9, 100) };
            give_back_shared();
            assert_eq!(THERE.load(Ordering::Relaxed), 0);
        }
        assert_eq!(bytes, [7; 100]);
        // One that ends has it.
        let buffer = NonNull::from(&mut bytes[..]);
        // SAFETY: as above.
        unsafe {
            let device = ExoHal::share(buffer, BufferDirection::DeviceToDriver);
            (device as *mut u8).write_bytes(9, 100);
            ExoHal::unshare(device, buffer, BufferDirection::DeviceToDriver);
        }
        assert_eq!((bytes, THERE.load(Ordering::Relaxed)), ([9; 100], 0));
    }
}

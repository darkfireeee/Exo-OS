use core::ptr::NonNull;

use spin::Mutex;
use virtio_drivers::{BufferDirection, Hal, PhysAddr, PAGE_SIZE};

/// Kernel-provided primitives used by the VirtIO HAL.
///
/// The storage driver crate stays independent from the kernel crate, so the
/// kernel installs these callbacks during ExoFS storage initialization. Without
/// installed callbacks the HAL fails closed instead of pretending that heap
/// virtual addresses are device-visible physical addresses.
#[derive(Clone, Copy)]
pub struct ExoHalOps {
    pub dma_alloc: fn(pages: usize) -> Option<(PhysAddr, NonNull<u8>)>,
    pub dma_dealloc: unsafe fn(paddr: PhysAddr, vaddr: NonNull<u8>, pages: usize) -> bool,
    pub mmio_phys_to_virt: unsafe fn(paddr: PhysAddr, size: usize) -> Option<NonNull<u8>>,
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

static HAL_OPS: Mutex<Option<ExoHalOps>> = Mutex::new(None);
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
        let ops = installed_ops()?;
        while pages != 0 {
            if let Some((paddr, vaddr)) = (ops.dma_alloc)(pages).filter(|&(paddr, _)| paddr != 0) {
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

/// The address for the device of a buffer that is in a region.
fn in_a_region(buffer: *const u8, len: usize) -> Option<PhysAddr> {
    let start = buffer as usize;
    let is_inside = |&&(region, size, _): &&(usize, usize, PhysAddr)| start >= region && start - region <= size && len <= size - (start - region);
    REGIONS.lock().iter().flatten().find(is_inside).map(|&(region, _, paddr)| paddr + (start - region))
}

pub struct ExoHal;

pub fn install_hal_ops(ops: ExoHalOps) {
    *HAL_OPS.lock() = Some(ops);
}

fn installed_ops() -> Option<ExoHalOps> {
    *HAL_OPS.lock()
}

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
        let Some(ops) = installed_ops() else {
            return (0, NonNull::dangling());
        };
        (ops.dma_alloc)(pages).unwrap_or_else(|| (0, NonNull::dangling()))
    }

    unsafe fn dma_dealloc(paddr: PhysAddr, vaddr: NonNull<u8>, pages: usize) -> i32 {
        let Some(ops) = installed_ops() else {
            return -1;
        };
        if unsafe { (ops.dma_dealloc)(paddr, vaddr, pages) } {
            0
        } else {
            -1
        }
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        let Some(ops) = installed_ops() else {
            panic!("exo-virtio-blk HAL MMIO mapping requested before HAL install");
        };
        unsafe { (ops.mmio_phys_to_virt)(paddr, size) }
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
        let Some(ops) = installed_ops() else {
            return 0;
        };
        let Some((paddr, vaddr)) = (ops.dma_alloc)(pages) else {
            return 0;
        };
        if paddr == 0 {
            return 0;
        }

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
            let _ = unsafe { (ops.dma_dealloc)(paddr, vaddr, pages) };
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
        if let Some(ops) = installed_ops() {
            let _ = unsafe { (ops.dma_dealloc)(record.paddr, record.vaddr, record.pages) };
        }
    }
}

#[cfg(test)]
pub fn clear_hal_state_for_test() {
    *HAL_OPS.lock() = None;
    *BOUNCE_TABLE.lock() = [None; MAX_BOUNCE_RECORDS];
    *REGIONS.lock() = [None; 4];
}

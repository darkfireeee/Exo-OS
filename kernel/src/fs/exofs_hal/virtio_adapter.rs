//! VirtIO-Blk legacy PCI block adapter, isolated DMA bounce pool, and global
//! block-device registry for ExoFS.
//!
//! Lives in `fs/exofs_hal/` so `fs/exofs/` remains decoupled from `exo_virtio_blk`,
//! kernel MMIO mapping, and platform boot-trace output.

extern crate alloc;

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::memory::core::{Frame, PageFlags, PhysAddr, VirtAddr, PAGE_SIZE};
use crate::memory::physical::allocator::{alloc_pages, free_pages};
use alloc::sync::Arc;
use core::ptr::NonNull;
use exo_virtio_blk::ExoVirtioBlkDevice;
use spin::{Mutex, MutexGuard};

pub const DEFAULT_VIRTIO_BLK_CAPACITY_BYTES: usize = 512 * 1024 * 1024;

pub struct VirtioBlockAdapter {
    pub device: Mutex<ExoVirtioBlkDevice>,
}

impl VirtioBlockAdapter {
    pub fn new_legacy_pci(io_base: u16) -> ExofsResult<Self> {
        let device =
            ExoVirtioBlkDevice::new_legacy_pci(io_base).map_err(|_| ExofsError::IoError)?;
        Ok(Self {
            device: Mutex::new(device),
        })
    }

    /// The device, ready for a request.
    fn lock(&self) -> ExofsResult<MutexGuard<'_, ExoVirtioBlkDevice>> {
        let mut device = self.device.lock();
        if self.device.was_cut() {
            device.start_again().map_err(|_| ExofsError::IoError)?;
            self.device.is_sound_again();
        }
        Ok(device)
    }

    /// Makes a request, and once more if it fails, with a device that starts again: what was damaged may have been the request, or
    /// the answer, and not the disk.
    fn ask<E>(&self, mut request: impl FnMut(&mut ExoVirtioBlkDevice) -> Result<(), E>) -> ExofsResult<()> {
        let mut device = self.lock()?;
        if request(&mut device).is_ok() {
            return Ok(());
        }
        device.start_again().map_err(|_| ExofsError::IoError)?;
        request(&mut device).map_err(|_| ExofsError::IoError)
    }
}

impl BlockDevice for VirtioBlockAdapter {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        self.ask(|device| device.read_blocks(lba, buf))
    }

    fn read_blocks(&self, lba: u64, out: &mut [u8]) -> ExofsResult<()> {
        self.read_block(lba, out)
    }

    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        self.write_block(lba, bytes)
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        self.ask(|device| device.write_blocks(lba, buf))
    }

    fn block_size(&self) -> u32 {
        self.device.lock().block_size()
    }

    fn total_blocks(&self) -> u64 {
        self.device.lock().total_blocks()
    }

    fn flush(&self) -> ExofsResult<()> {
        self.ask(ExoVirtioBlkDevice::flush)
    }
}

pub static GLOBAL_DISK: Mutex<Option<Arc<dyn BlockDevice>>> = Mutex::new(None);

pub fn register_global_disk(device: Arc<dyn BlockDevice>) -> bool {
    let mut disk = GLOBAL_DISK.lock();
    if disk.is_some() {
        return false;
    }
    *disk = Some(device);
    true
}

/// Clones the currently registered global disk handle, if any.
pub fn current_global_disk() -> Option<Arc<dyn BlockDevice>> {
    GLOBAL_DISK.lock().as_ref().map(Arc::clone)
}

/// Unconditionally replaces the global disk (used by `partition_scan` to wrap
/// the raw disk in a `PartitionOffsetDevice`).
pub fn replace_global_disk(device: Arc<dyn BlockDevice>) {
    *GLOBAL_DISK.lock() = Some(device);
}

fn pages_to_order(pages: usize) -> Option<usize> {
    if pages == 0 {
        return None;
    }
    let mut order = 0usize;
    let mut covered = 1usize;
    while covered < pages {
        covered = covered.checked_shl(1)?;
        order = order.checked_add(1)?;
    }
    Some(order)
}

// MEM-DMA-ISO — dedicated DMA bounce-page pool (DMA/heap isolation).
const DMA_POOL_MAX_ORDER: usize = 8;
const DMA_POOL_CAP_PER_ORDER: usize = 16;

struct DmaBouncePool {
    free: [[u64; DMA_POOL_CAP_PER_ORDER]; DMA_POOL_MAX_ORDER],
    count: [usize; DMA_POOL_MAX_ORDER],
}

impl DmaBouncePool {
    const fn new() -> Self {
        Self {
            free: [[0u64; DMA_POOL_CAP_PER_ORDER]; DMA_POOL_MAX_ORDER],
            count: [0usize; DMA_POOL_MAX_ORDER],
        }
    }

    fn pop(&mut self, order: usize) -> Option<u64> {
        if order >= DMA_POOL_MAX_ORDER || self.count[order] == 0 {
            return None;
        }
        self.count[order] -= 1;
        Some(self.free[order][self.count[order]])
    }

    fn push(&mut self, order: usize, phys: u64) -> bool {
        if order >= DMA_POOL_MAX_ORDER || self.count[order] >= DMA_POOL_CAP_PER_ORDER {
            return false;
        }
        self.free[order][self.count[order]] = phys;
        self.count[order] += 1;
        true
    }
}

static DMA_BOUNCE_POOL: Mutex<DmaBouncePool> = Mutex::new(DmaBouncePool::new());

pub(crate) fn kernel_dma_alloc(pages: usize) -> Option<(usize, NonNull<u8>)> {
    let order = pages_to_order(pages)?;

    let reused = DMA_BOUNCE_POOL.lock().pop(order);
    if let Some(phys) = reused {
        let pa = PhysAddr::new(phys);
        let virt = crate::memory::core::phys_to_virt(pa);
        let ptr = NonNull::new(virt.as_u64() as *mut u8)?;
        unsafe {
            core::ptr::write_bytes(ptr.as_ptr(), 0, (1usize << order) * PAGE_SIZE);
        }
        return Some((phys as usize, ptr));
    }

    let frame = alloc_pages(
        order,
        crate::memory::core::AllocFlags::DMA32
            | crate::memory::core::AllocFlags::ZEROED
            | crate::memory::core::AllocFlags::PIN,
    )
    .ok()?;
    let phys = frame.start_address();
    let virt = crate::memory::core::phys_to_virt(phys);
    Some((
        phys.as_u64() as usize,
        NonNull::new(virt.as_u64() as *mut u8)?,
    ))
}

unsafe fn kernel_dma_dealloc(paddr: usize, _vaddr: NonNull<u8>, pages: usize) -> bool {
    let Some(order) = pages_to_order(pages) else {
        return false;
    };
    if DMA_BOUNCE_POOL.lock().push(order, paddr as u64) {
        return true;
    }
    let frame = Frame::containing(PhysAddr::new(paddr as u64));
    free_pages(frame, order).is_ok()
}

/// # Safety
/// `paddr` must be the registers of a device that the caller owns.
pub(crate) unsafe fn kernel_mmio_phys_to_virt(paddr: usize, size: usize) -> Option<NonNull<u8>> {
    use crate::arch::x86_64::memory_iface::KERNEL_FAULT_ALLOC;
    use crate::memory::virt::address_space::kernel::KERNEL_AS;

    if size == 0 {
        return None;
    }
    let page_mask = PAGE_SIZE as u64 - 1;
    let phys = PhysAddr::new(paddr as u64);
    let page_phys = PhysAddr::new(phys.as_u64() & !page_mask);
    let page_off = (phys.as_u64() & page_mask) as usize;
    let map_size = page_off.checked_add(size)?;
    let pages = map_size.checked_add(PAGE_SIZE - 1)? / PAGE_SIZE;
    let virt_base = KERNEL_AS.reserve_vmalloc_pages(pages).ok()?;
    let flags = PageFlags::KERNEL_DMA | PageFlags::WRITE_THROUGH;

    for page_idx in 0..pages {
        let virt = VirtAddr::new(virt_base.as_u64() + (page_idx * PAGE_SIZE) as u64);
        let frame = Frame::containing(PhysAddr::new(
            page_phys.as_u64() + (page_idx * PAGE_SIZE) as u64,
        ));
        if unsafe { KERNEL_AS.map(virt, frame, flags, &KERNEL_FAULT_ALLOC) }.is_err() {
            for unmap_idx in 0..page_idx {
                let unmap_virt = VirtAddr::new(virt_base.as_u64() + (unmap_idx * PAGE_SIZE) as u64);
                let _ = unsafe { KERNEL_AS.unmap(unmap_virt) };
            }
            return None;
        }
    }

    let virt = virt_base.as_u64().checked_add(page_off as u64)?;
    NonNull::new(virt as *mut u8)
}

/// What the driver gets from the kernel (`exo_virtio_blk::hal`).
#[no_mangle]
extern "Rust" fn exo_virtio_dma_alloc(pages: usize) -> Option<(usize, NonNull<u8>)> {
    kernel_dma_alloc(pages)
}

/// # Safety
/// What `exo_virtio_dma_alloc` has given, and that no device uses any more.
#[no_mangle]
unsafe extern "Rust" fn exo_virtio_dma_dealloc(paddr: usize, vaddr: NonNull<u8>, pages: usize) -> bool {
    // SAFETY: caller's contract.
    unsafe { kernel_dma_dealloc(paddr, vaddr, pages) }
}

/// # Safety
/// The registers of a device that the caller owns.
#[no_mangle]
unsafe extern "Rust" fn exo_virtio_mmio(paddr: usize, size: usize) -> Option<NonNull<u8>> {
    // SAFETY: caller's contract.
    unsafe { kernel_mmio_phys_to_virt(paddr, size) }
}

#[no_mangle]
extern "Rust" fn exo_virtio_phys_of(vaddr: usize) -> Option<usize> {
    use crate::memory::core::layout::{PHYS_MAP_BASE, PHYS_MAP_END};
    (PHYS_MAP_BASE.as_u64()..PHYS_MAP_END.as_u64()).contains(&(vaddr as u64)).then(|| vaddr - PHYS_MAP_BASE.as_u64() as usize)
}

#[inline(always)]
fn vdbg(tag: u8) {
    super::x86_platform::boot_trace_pair(b'V', tag);
}

/// Opens the first virtio-blk disk, without registering it.
pub fn open_legacy_pci() -> Option<Arc<dyn BlockDevice>> {
    vdbg(b'0');
    let Some(io_base) = crate::drivers::find_virtio_blk_legacy_io_port() else {
        vdbg(b'X');
        return None;
    };
    let adapter = VirtioBlockAdapter::new_legacy_pci(io_base).ok()?;
    vdbg(b'1');
    Some(Arc::new(adapter))
}

pub fn has_global_disk() -> bool {
    GLOBAL_DISK.lock().is_some()
}

pub fn flush_global_disk() -> ExofsResult<()> {
    current_global_disk().ok_or(ExofsError::Resource)?.flush()
}

/// Returns the size in bytes of the currently registered global disk.
///
/// # Fallback
/// The 512 MiB fallback is returned when no disk is registered. It MUST NOT be
/// used as the mount size — all callers on the mount/commit path are gated by
/// `has_global_disk()`.
pub fn default_global_disk_size_bytes() -> u64 {
    GLOBAL_DISK
        .lock()
        .as_ref()
        .map(|disk| disk.total_blocks().saturating_mul(disk.block_size() as u64))
        .unwrap_or(DEFAULT_VIRTIO_BLK_CAPACITY_BYTES as u64)
}

/// Unregisters the global block device so no subsequent ExoFS I/O can reach it
/// (e.g., after rejecting an out-of-bounds GPT partition at mount time).
pub fn unregister_global_disk() {
    *GLOBAL_DISK.lock() = None;
}

#[cfg(test)]
pub fn set_global_disk_for_test(device: Arc<dyn BlockDevice>) {
    let mut disk = GLOBAL_DISK.lock();
    *disk = Some(device);
    crate::fs::exofs::store::forget();
}

#[cfg(test)]
pub fn clear_global_disk_for_test() {
    let mut disk = GLOBAL_DISK.lock();
    *disk = None;
    #[cfg(test)]
    crate::fs::exofs::store::forget();
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct CountingBlockDevice {
        flushes: AtomicUsize,
    }

    impl CountingBlockDevice {
        fn new() -> Self {
            Self {
                flushes: AtomicUsize::new(0),
            }
        }
    }

    impl BlockDevice for CountingBlockDevice {
        fn read_block(&self, _lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
            buf.fill(0);
            Ok(())
        }

        fn write_block(&self, _lba: u64, _buf: &[u8]) -> ExofsResult<()> {
            Ok(())
        }

        fn block_size(&self) -> u32 {
            4096
        }

        fn total_blocks(&self) -> u64 {
            1024
        }

        fn flush(&self) -> ExofsResult<()> {
            self.flushes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn flush_global_disk_delegates_to_registered_device() {
        let device = Arc::new(CountingBlockDevice::new());
        set_global_disk_for_test(device.clone());
        assert!(flush_global_disk().is_ok());
        assert_eq!(device.flushes.load(Ordering::Relaxed), 1);
        clear_global_disk_for_test();
    }
}

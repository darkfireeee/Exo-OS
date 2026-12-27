//! What each driver holds: pages, registers and ranges.

use alloc::vec::Vec;
use spin::{Mutex, RwLock};

use crate::memory::dma::core::mapping::IOVA_ALLOCATOR;
use crate::memory::dma::core::types::{DmaError, IommuDomainId, IovaAddr};
use crate::memory::physical::frame::descriptor::{FrameFlags, FRAME_DESCRIPTORS};
use crate::memory::virt::UserAddressSpace;
use crate::memory::{free_pages, Frame, PhysAddr};
use crate::process::core::pid::Pid;
use crate::process::PROCESS_REGISTRY;

use super::{MAX_DMA_ALLOC_RECORDS, PAGE_SIZE};
use super::memory::unmap_dma_alloc_record;

/// Physical page pinned in memory (prevents swapping).
pub struct PinnedPage {
    pub phys: PhysAddr,
    pub(super) frame: Frame,
}

impl PinnedPage {
    pub fn unpin(&self) {
        unpin_frame(self.frame);
    }
}

pub struct PageProtection {
    pub writable: bool,
}

impl PageProtection {
    pub const WRITE: Self = PageProtection { writable: true };
    #[inline]
    pub const fn requires_write(&self) -> bool {
        self.writable
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }
}

#[derive(Debug)]
pub enum CowError {
    OutOfMemory,
    InvalidAddress,
}

pub(super) struct PinnedFrameRef {
    pub(super) frame: Frame,
    refs: usize,
}

pub(super) struct MmioRecord {
    pub(super) pid: u32,
    pub(super) phys_base: PhysAddr,
    pub(super) size: usize,
    pub(super) map_base: u64,
    pub(super) virt_base: u64,
    pub(super) map_size: usize,
}

static PINNED_FRAMES: RwLock<Vec<PinnedFrameRef>> = RwLock::new(Vec::new());
pub(super) static MMIO_MAP_TABLE: RwLock<Vec<MmioRecord>> = RwLock::new(Vec::new());
pub(super) static DMA_IOVA_SERIALIZER: Mutex<()> = Mutex::new(());

#[inline]
pub(super) fn align_down(value: usize) -> usize {
    value & !(PAGE_SIZE - 1)
}

#[inline]
pub(super) fn align_up(value: usize) -> usize {
    (value + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

fn checked_range(base: usize, size: usize) -> Option<(usize, usize)> {
    if size == 0 {
        return None;
    }

    let end = base.checked_add(size)?;
    Some((base, end))
}

pub(super) fn ranges_overlap(lhs_base: usize, lhs_size: usize, rhs_base: usize, rhs_size: usize) -> bool {
    let Some((lhs_start, lhs_end)) = checked_range(lhs_base, lhs_size) else {
        return false;
    };
    let Some((rhs_start, rhs_end)) = checked_range(rhs_base, rhs_size) else {
        return false;
    };

    lhs_start < rhs_end && rhs_start < lhs_end
}

pub(super) fn user_as_for_pid(pid: u32) -> Option<&'static UserAddressSpace> {
    let pcb = PROCESS_REGISTRY.find_by_pid(Pid(pid))?;
    let ptr = pcb.address_space_ptr() as *const UserAddressSpace;
    if ptr.is_null() {
        return None;
    }

    // SAFETY: non-null ptr (verified), published by lifecycle/create as
    // a 'static UserAddressSpace tied to the PCB; the PCB remains alive in
    // PROCESS_REGISTRY for the duration of the calling syscall.
    Some(unsafe { &*ptr })
}

pub(super) fn pin_frame(frame: Frame) {
    let mut pinned = PINNED_FRAMES.write();
    if let Some(entry) = pinned.iter_mut().find(|entry| entry.frame == frame) {
        entry.refs += 1;
        return;
    }

    FRAME_DESCRIPTORS.get(frame).set_flag(FrameFlags::PINNED);
    pinned.push(PinnedFrameRef { frame, refs: 1 });
}

fn unpin_frame(frame: Frame) {
    let mut pinned = PINNED_FRAMES.write();
    let Some(pos) = pinned.iter().position(|entry| entry.frame == frame) else {
        return;
    };

    if pinned[pos].refs > 1 {
        pinned[pos].refs -= 1;
        return;
    }

    pinned.remove(pos);
    drop(pinned);
    if FRAME_DESCRIPTORS.get(frame).unpin() {
        // Its program has given it back while the device had it.
        let _is_back = free_pages(frame, 0).is_ok();
    }
}

pub struct DmaRecord {
    pub pid: u32,
    pub domain: IommuDomainId,
    pub iova_base: IovaAddr,
    pub pinned_pages: Vec<PinnedPage>,
    pub size: usize,
}

pub static DMA_MAP_TABLE: RwLock<Vec<DmaRecord>> = RwLock::new(Vec::new());

#[derive(Clone, Copy)]
pub struct DmaAllocRecord {
    pub pid: u32,
    pub domain: IommuDomainId,
    pub iova: IovaAddr,
    pub virt: u64,
    pub size: usize,
    pub frame: Frame,
    pub order: usize,
}

pub struct DmaAllocTable {
    records: [Option<DmaAllocRecord>; MAX_DMA_ALLOC_RECORDS],
}

impl DmaAllocTable {
    pub const fn new() -> Self {
        Self {
            records: [None; MAX_DMA_ALLOC_RECORDS],
        }
    }

    fn size_for(&self, pid: u32, iova: IovaAddr) -> Option<usize> {
        self.records
            .iter()
            .flatten()
            .find(|record| record.pid == pid && record.iova == iova)
            .map(|record| record.size)
    }

    pub(super) fn contains(&self, pid: u32, iova: IovaAddr) -> bool {
        self.records
            .iter()
            .flatten()
            .any(|record| record.pid == pid && record.iova == iova)
    }

    pub(super) fn insert(&mut self, record: DmaAllocRecord) -> Result<(), DmaError> {
        if self.records.iter().flatten().any(|existing| {
            existing.pid == record.pid
                && existing.domain == record.domain
                && existing.iova == record.iova
        }) {
            return Err(DmaError::InvalidParams);
        }

        if let Some(slot) = self.records.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(record);
            return Ok(());
        }

        Err(DmaError::OutOfMemory)
    }

    pub(super) fn remove(
        &mut self,
        pid: u32,
        iova: IovaAddr,
        domain: IommuDomainId,
    ) -> Option<DmaAllocRecord> {
        for slot in &mut self.records {
            if matches!(
                slot,
                Some(record)
                    if record.pid == pid && record.iova == iova && record.domain == domain
            ) {
                return slot.take();
            }
        }
        None
    }

    pub(super) fn revoke_pid(&mut self, pid: u32) -> usize {
        let mut released = 0usize;
        for slot in &mut self.records {
            if matches!(slot, Some(record) if record.pid == pid) {
                if let Some(record) = slot.take() {
                    unmap_dma_alloc_record(&record);
                    let _ = IOVA_ALLOCATOR.unmap(record.iova, record.domain);
                    let _ = free_pages(record.frame, record.order);
                    released += 1;
                }
            }
        }
        released
    }
}

pub static DMA_ALLOC_TABLE: RwLock<DmaAllocTable> = RwLock::new(DmaAllocTable::new());

/// True if the kernel has mapped DMA memory or registers in `pid`.
pub(super) fn holds_given_memory(pid: u32) -> bool {
    DMA_ALLOC_TABLE.read().records.iter().flatten().any(|record| record.pid == pid)
        || MMIO_MAP_TABLE.read().iter().any(|record| record.pid == pid)
}

pub fn dma_alloc_size_for_pid(pid: u32, iova: IovaAddr) -> Option<usize> {
    DMA_ALLOC_TABLE.read().size_for(pid, iova)
}

pub(super) fn rollback_pinned_pages(pinned: &[PinnedPage]) {
    for page in pinned {
        page.unpin();
    }
}

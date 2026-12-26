// ipc/shared_memory/mapping.rs — Mapping SHM regions into address spaces
//
// This module manages the association between an SHM region (ShmDescriptor) and a
// process virtual address space.
//
// In Exo-OS, the memory manager manages page tables. This module is an
// IPC layer that:
//   1. Records active mappings (which region -> which process)
//   2. Validates permissions on each access
//   3. Delegates the actual mapping to the memory manager (opaque interface)
//   4. Applies the NO_COW flag to all mapped pages
//
// Mapping hooks (MapPageFn / UnmapPageFn) are connected at boot via
// `ipc::ipc_install_vmm_hooks()`. Without installed hooks, shm_map() fails in
// production; simulated virt=phys mode is restricted to the `dev_no_vmm` feature.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::scheduler::sync::spinlock::SpinLock;

// ---------------------------------------------------------------------------
// Memory manager hook (future interface)
// ---------------------------------------------------------------------------

/// Function pointer type to map a physical page into virtual memory.
/// To connect with memory::virtual::map_page() during integration.
///
/// Arguments: (phys_addr, virt_addr, flags, process_id)
/// Return:    0 = ok, non-zero = error
pub type MapPageFn = unsafe fn(phys: u64, virt: u64, flags: u32, pid: u32) -> i32;

/// Optional page mapping hook (None = simulated mapping)
static MAP_PAGE_HOOK: SpinLock<Option<MapPageFn>> = SpinLock::new(None);

/// Optional page unmapping hook
pub type UnmapPageFn = unsafe fn(virt: u64, pid: u32) -> i32;
static UNMAP_PAGE_HOOK: SpinLock<Option<UnmapPageFn>> = SpinLock::new(None);
static VMM_HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);

#[inline]
fn refresh_vmm_hooks_ready() {
    let ready = MAP_PAGE_HOOK.lock().is_some() && UNMAP_PAGE_HOOK.lock().is_some();
    VMM_HOOKS_INSTALLED.store(ready, Ordering::Release);
}

/// Registers the mapping hook provided by the memory manager.
pub fn register_map_hook(f: MapPageFn) {
    *MAP_PAGE_HOOK.lock() = Some(f);
    refresh_vmm_hooks_ready();
}

/// Registers the unmapping hook provided by the memory manager.
pub fn register_unmap_hook(f: UnmapPageFn) {
    *UNMAP_PAGE_HOOK.lock() = Some(f);
    refresh_vmm_hooks_ready();
}

// ---------------------------------------------------------------------------
// Mapping registration
// ---------------------------------------------------------------------------

/// Maximum number of simultaneously active mappings
pub const MAX_SHM_MAPPINGS: usize = 2048;

const SHM_MAPPING_FREE: u32 = 0;
const SHM_MAPPING_RESERVED: u32 = 1;
const SHM_MAPPING_ACTIVE: u32 = 2;

/// Represents an active mapping: (region, process, virtual address)
#[repr(C, align(64))]
pub struct ShmMapping {
    /// Index of the SHM region in SHM_DESC_DIR
    pub desc_idx: AtomicU32,
    /// Identifier of the process requesting the mapping
    pub process_id: AtomicU32,
    /// Virtual base address of the mapping in the process space
    pub virt_base: AtomicU64,
    /// Effective permissions of the mapping (intersection of creator + requester)
    pub permissions: AtomicU32,
    /// Number of mapped pages
    pub mapped_pages: AtomicU32,
    /// Creation timestamp of the mapping
    pub created_at: AtomicU64,
    /// Active / freed mapping
    pub active: AtomicU32,
    _pad: [u8; 12],
}

// SAFETY: all fields are atomic
unsafe impl Sync for ShmMapping {}
unsafe impl Send for ShmMapping {}

impl ShmMapping {
    pub const fn new_uninit() -> Self {
        Self {
            desc_idx: AtomicU32::new(u32::MAX),
            process_id: AtomicU32::new(0),
            virt_base: AtomicU64::new(0),
            permissions: AtomicU32::new(0),
            mapped_pages: AtomicU32::new(0),
            created_at: AtomicU64::new(0),
            active: AtomicU32::new(0),
            _pad: [0u8; 12],
        }
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) == SHM_MAPPING_ACTIVE
    }

    pub(crate) fn mark_active(&self) {
        self.active.store(SHM_MAPPING_ACTIVE, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Active mappings table
// ---------------------------------------------------------------------------

/// Global table of active SHM mappings
pub(crate) struct ShmMappingTable {
    entries: [ShmMapping; MAX_SHM_MAPPINGS],
    count: usize,
}

// SAFETY: access protected by SpinLock
unsafe impl Send for ShmMappingTable {}

impl ShmMappingTable {
    const fn new() -> Self {
        const INIT: ShmMapping = ShmMapping::new_uninit();
        Self {
            entries: [INIT; MAX_SHM_MAPPINGS],
            count: 0,
        }
    }

    pub(crate) fn alloc(&mut self) -> Option<usize> {
        for i in 0..MAX_SHM_MAPPINGS {
            if self.entries[i].active.load(Ordering::Acquire) == SHM_MAPPING_FREE {
                self.entries[i]
                    .active
                    .store(SHM_MAPPING_RESERVED, Ordering::Release);
                self.count += 1;
                return Some(i);
            }
        }
        None
    }

    pub(crate) fn free(&mut self, idx: usize) -> bool {
        if idx < MAX_SHM_MAPPINGS
            && self.entries[idx].active.load(Ordering::Acquire) != SHM_MAPPING_FREE
        {
            let entry = &self.entries[idx];
            entry.desc_idx.store(u32::MAX, Ordering::Relaxed);
            entry.process_id.store(0, Ordering::Relaxed);
            entry.virt_base.store(0, Ordering::Relaxed);
            entry.permissions.store(0, Ordering::Relaxed);
            entry.mapped_pages.store(0, Ordering::Relaxed);
            entry.created_at.store(0, Ordering::Relaxed);
            entry.active.store(SHM_MAPPING_FREE, Ordering::Release);
            self.count = self.count.saturating_sub(1);
            true
        } else {
            false
        }
    }

    pub(crate) fn entry(&self, idx: usize) -> Option<&ShmMapping> {
        self.entries.get(idx)
    }
}

pub(crate) static SHM_MAPPING_TABLE: SpinLock<ShmMappingTable> =
    SpinLock::new(ShmMappingTable::new());

// ---------------------------------------------------------------------------
// Mapping operation
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_table_reserves_slots_before_activation() {
        let mut table = ShmMappingTable::new();

        let first = table.alloc().expect("first reservation");
        let second = table.alloc().expect("second reservation");

        assert_ne!(first, second);
        assert_eq!(table.count, 2);
        assert!(!table.entries[first].is_active());
        assert!(!table.entries[second].is_active());

        table.entries[first].mark_active();
        assert!(table.entries[first].is_active());
        assert!(!table.entries[second].is_active());
    }

    #[test]
    fn mapping_table_free_releases_reserved_slot_and_count() {
        let mut table = ShmMappingTable::new();
        let idx = table.alloc().expect("reservation");

        assert_eq!(table.count, 1);
        assert!(table.free(idx));
        assert_eq!(table.count, 0);

        let reused = table.alloc().expect("reused slot");
        assert_eq!(reused, idx);
    }
}

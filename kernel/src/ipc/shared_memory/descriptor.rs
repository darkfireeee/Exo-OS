// ipc/shared_memory/descriptor.rs — SHM region descriptor for Exo-OS
//
// ShmDescriptor is the main structure describing an IPC shared memory
// region: identifier, size, owner, permissions, list of associated
// physical pages.
//
// Constraints:
//   - Maximum size: SHM_MAX_PAGES * PAGE_SIZE (256 × 4 KiB = 1 MiB)
//   - No dynamic allocation — inline page list (MAX_SHM_PAGES_PER_DESC)
//   - All pages must have the NO_COW flag

use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::ipc::core::types::ProcessId;
use crate::ipc::shared_memory::page::PhysAddr;
use crate::ipc::shared_memory::pool::{shm_page_phys};

// ---------------------------------------------------------------------------
// SHM Identifiers
// ---------------------------------------------------------------------------

/// Unique identifier of an SHM region
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct ShmId(u32);

impl ShmId {
    #[cfg(test)]
    pub const INVALID: Self = Self(0);
}

// ---------------------------------------------------------------------------
// Maximum number of pages per descriptor
// ---------------------------------------------------------------------------

/// Maximum number of physical pages per SHM region (inline limit)
pub const MAX_SHM_PAGES_PER_DESC: usize = 64; // 64 × 4 KiB = 256 KiB max

// ---------------------------------------------------------------------------
// SHM region state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ShmState {
    /// Uninitialized
    Uninitialized = 0,
    /// Active and accessible
    Active = 1,
    /// Closing in progress (no new mappings allowed)
    Closing = 2,
    /// Destroyed
    Destroyed = 3,
}

impl ShmState {
    fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Active,
            2 => Self::Closing,
            3 => Self::Destroyed,
            _ => Self::Uninitialized,
        }
    }
}

// ---------------------------------------------------------------------------
// ShmDescriptor — main structure
// ---------------------------------------------------------------------------

/// Descriptor of an IPC shared memory region.
///
/// Contains all metadata and the list of physical pages
/// composing the region.
#[repr(C, align(64))]
pub struct ShmDescriptor {
    /// Unique identifier of the region
    pub id: ShmId,
    /// Owner process
    pub owner: ProcessId,
    /// Current state
    pub state: AtomicU32,
    /// Permissions declared at creation
    pub permissions: u8,
    _perm_pad: [u8; 3],
    /// Number of allocated pages
    pub page_count: AtomicU32,
    /// Total size in bytes (page_count * PAGE_SIZE)
    pub size_bytes: u64,
    /// Active mapping count (references by processes)
    pub mapping_count: AtomicU32,
    /// Creation timestamp (ns since boot)
    pub created_at: AtomicU64,
    /// Last access timestamp
    pub last_access: AtomicU64,
    /// Total access count
    pub access_count: AtomicU64,
    /// Page indices in the SHM pool (MAX_SHM_PAGES_PER_DESC max)
    pub pages: [AtomicU32; MAX_SHM_PAGES_PER_DESC],
    _pad: [u8; 8],
}

// SAFETY: ShmId(u32) + ProcessId(u32) are Copy; AtomicU32/AtomicU64 are Sync
unsafe impl Sync for ShmDescriptor {}
unsafe impl Send for ShmDescriptor {}

impl ShmDescriptor {
    /// Creates an uninitialized descriptor
    #[cfg(test)]
    pub const fn new_uninit() -> Self {
        const INIT_ATOMIC: AtomicU32 = AtomicU32::new(u32::MAX);
        Self {
            id: ShmId::INVALID,
            owner: ProcessId(0),
            state: AtomicU32::new(ShmState::Uninitialized as u32),
            permissions: 0,
            _perm_pad: [0u8; 3],
            page_count: AtomicU32::new(0),
            size_bytes: 0,
            mapping_count: AtomicU32::new(0),
            created_at: AtomicU64::new(0),
            last_access: AtomicU64::new(0),
            access_count: AtomicU64::new(0),
            pages: [INIT_ATOMIC; MAX_SHM_PAGES_PER_DESC],
            _pad: [0u8; 8],
        }
    }

    pub fn state(&self) -> ShmState {
        ShmState::from_u32(self.state.load(Ordering::Acquire))
    }

    pub fn is_active(&self) -> bool {
        self.state() == ShmState::Active
    }

    pub fn page_count(&self) -> usize {
        self.page_count.load(Ordering::Acquire) as usize
    }

    /// Returns the physical address of page `i` of the region.
    pub fn page_phys(&self, i: usize) -> Option<PhysAddr> {
        if i >= self.page_count() {
            return None;
        }
        let idx = self.pages[i].load(Ordering::Relaxed) as usize;
        shm_page_phys(idx)
    }

    /// Increments the active mapping counter.
    pub fn add_mapping(&self) {
        self.mapping_count.fetch_add(1, Ordering::Relaxed);
        self.access_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrements the active mapping counter.
    /// Returns `true` if there are no more active mappings.
    pub fn remove_mapping(&self) -> bool {
        let mut current = self.mapping_count.load(Ordering::Acquire);
        loop {
            if current == 0 {
                return true;
            }
            match self.mapping_count.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(prev) => return prev == 1,
                Err(next) => current = next,
            }
        }
    }

    #[cfg(test)]
    pub fn mapping_count(&self) -> u32 {
        self.mapping_count.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Descriptor directory allocator
// ---------------------------------------------------------------------------

/// Maximum number of SHM regions that can coexist simultaneously
pub const MAX_SHM_REGIONS: usize = 1024;

/// Entry in the SHM descriptor directory
pub struct ShmDescEntry {
    pub desc: MaybeUninit<ShmDescriptor>,
    pub used: bool,
}

impl ShmDescEntry {
    pub const fn new() -> Self {
        Self {
            desc: MaybeUninit::uninit(),
            used: false,
        }
    }
}

/// Global SHM descriptor directory (protected by SpinLock)
pub struct ShmDescDirectory {
    entries: [ShmDescEntry; MAX_SHM_REGIONS],
    count: usize,
}

// SAFETY: access protected by SpinLock in the global table
unsafe impl Send for ShmDescDirectory {}

impl ShmDescDirectory {
    pub const fn new() -> Self {
        const INIT: ShmDescEntry = ShmDescEntry::new();
        Self {
            entries: [INIT; MAX_SHM_REGIONS],
            count: 0,
        }
    }

    pub unsafe fn get(&self, idx: usize) -> Option<&ShmDescriptor> {
        if idx < MAX_SHM_REGIONS && self.entries[idx].used {
            Some(self.entries[idx].desc.assume_init_ref())
        } else {
            None
        }
    }
}

use crate::scheduler::sync::spinlock::SpinLock;

pub static SHM_DESC_DIR: SpinLock<ShmDescDirectory> = SpinLock::new(ShmDescDirectory::new());

// ---------------------------------------------------------------------------
// High-level public API
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_mapping_on_zero_does_not_underflow() {
        let desc = ShmDescriptor::new_uninit();

        assert!(desc.remove_mapping());
        assert_eq!(desc.mapping_count(), 0);
    }

    #[test]
    fn add_remove_mapping_round_trip() {
        let desc = ShmDescriptor::new_uninit();

        desc.add_mapping();
        assert_eq!(desc.mapping_count(), 1);
        assert!(desc.remove_mapping());
        assert_eq!(desc.mapping_count(), 0);
    }
}

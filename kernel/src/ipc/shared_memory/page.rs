// ipc/shared_memory/page.rs — Shared pages management (NO_COW) for Exo-OS
//
// This module manages physical pages used for IPC shared memory.
// Each page is identified by its physical address and holds an atomic reference
// count. The NO_COW flag is mandatory: the page must never be duplicated
// upon fork (Exo-OS architectural constraint).
//
// Rules:
//   RULE NO-ALLOC: no Vec/Box on hot path
//   FLAG NO_COW mandatory on all IPC SHM pages

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// Shared page flags
// ---------------------------------------------------------------------------

/// Mapping flags of an SHM page
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageFlags(pub u32);

impl PageFlags {
    /// Readable page
    pub const READ: Self = Self(1 << 0);
    /// Writable page
    pub const WRITE: Self = Self(1 << 1);
    /// No Copy-on-Write — MANDATORY for IPC SHM
    pub const NO_COW: Self = Self(1 << 3);
    /// Page pinned in memory (non-swappable)
    pub const PINNED: Self = Self(1 << 4);
    /// Page mapped in multiple address spaces
    pub const SHARED: Self = Self(1 << 5);
    /// Combined read + write + no_cow + pinned (SHM default)
    pub const SHM_DEFAULT: Self =
        Self(Self::READ.0 | Self::WRITE.0 | Self::NO_COW.0 | Self::PINNED.0 | Self::SHARED.0);
}

// ---------------------------------------------------------------------------
// Page identification
// ---------------------------------------------------------------------------

/// Standard page size (4 KiB)
pub const PAGE_SIZE: usize = 4096;

/// Physical address aligned to PAGE_SIZE — newtyped wrapper
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct PhysAddr(pub u64);

// ---------------------------------------------------------------------------
// SHM page descriptor
// ---------------------------------------------------------------------------

/// Descriptor of a physical page belonging to the IPC SHM pool.
/// Size: exactly 64 bytes (one cache line).
#[repr(C, align(64))]
pub struct ShmPage {
    /// Physical address of the page (atomic to prevent immutable-static mutation UB)
    pub phys_addr: AtomicU64,
    /// Atomic reference count
    pub refcount: AtomicU32,
    /// Page flags (encoded PageFlags)
    pub flags: AtomicU32,
    /// Index in parent pool
    pub pool_index: AtomicU32,
    /// Generation (reuse version — ABA detection)
    pub generation: AtomicU32,
    /// Identifier of last process mapping this page
    pub last_mapper_pid: AtomicU32,
    /// Allocation timestamp (ns since boot)
    pub alloc_ts: AtomicU64,
    /// Number of times this page has been reused
    pub reuse_count: AtomicU32,
    _pad: [u8; 4],
}

// SAFETY: all mutable fields are atomic
unsafe impl Sync for ShmPage {}
unsafe impl Send for ShmPage {}

impl ShmPage {
    /// Creates an uninitialized page descriptor (phys_addr = NULL)
    pub const fn new_uninit() -> Self {
        Self {
            phys_addr: AtomicU64::new(0),
            refcount: AtomicU32::new(0),
            flags: AtomicU32::new(0),
            pool_index: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            last_mapper_pid: AtomicU32::new(0),
            alloc_ts: AtomicU64::new(0),
            reuse_count: AtomicU32::new(0),
            _pad: [0u8; 4],
        }
    }

    /// Initializes page with a physical address and its flags.
    pub fn init(&self, phys: PhysAddr, pool_idx: u32, flags: PageFlags) {
        self.phys_addr.store(phys.0, Ordering::Release);
        self.flags
            .store(flags.0 | PageFlags::NO_COW.0, Ordering::Relaxed);
        self.pool_index.store(pool_idx, Ordering::Relaxed);
        self.refcount.store(0, Ordering::Release);
    }

    /// Returns the physical address of this page.
    #[inline(always)]
    pub fn phys(&self) -> PhysAddr {
        PhysAddr(self.phys_addr.load(Ordering::Acquire))
    }
}

// SAFETY: phys_addr is assigned only once at init; subsequent read is safe.
// (Rust cannot express this in the type system — UnsafeCell is normally used but
// field is actually write-once, so direct read is acceptable here.)

// kernel/src/memory/dma/iommu/domain.rs
//
// IOMMU domains — isolation between devices and address spaces.
// A domain groups a set of devices sharing the same
// IOVA space and the same IOMMU page tables.
//
// LAYER 0 — no external dependencies.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::memory::core::types::PhysAddr;
use crate::memory::dma::core::types::{DmaError, IommuDomainId, IovaAddr};

// ─────────────────────────────────────────────────────────────────────────────
// CONSTANTS
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_DOMAINS: usize = 256;
pub const MAX_DEVICES_PER_DOMAIN: usize = 64;
/// Identity domain ID (passthrough — no translation).
pub const IDENTITY_DOMAIN_ID: IommuDomainId = IommuDomainId(0);

// ─────────────────────────────────────────────────────────────────────────────
// DOMAIN TYPES
// ─────────────────────────────────────────────────────────────────────────────

/// IOMMU domain type.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum DomainType {
    /// Identity: IOVA == PhysAddr (total passthrough).
    Identity = 0,
    /// Full translation via IOMMU page tables.
    Translated = 1,
    /// Partial translation (host + selective passthrough).
    Hybrid = 2,
    /// Blocked domain: all DMA accesses are denied.
    Blocked = 3,
    /// IOVA == PhysAddr, but only for the memory that was given (`drivers/iommu/confine.rs`).
    Confined = 4,
}

// ─────────────────────────────────────────────────────────────────────────────
// DEVICE IDENTIFIER (BDF)
// ─────────────────────────────────────────────────────────────────────────────

/// PCI identifier of a device (Bus:Device:Function).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(C)]
pub struct PciBdf {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    _pad: u8,
}

impl PciBdf {
    pub const fn new(bus: u8, dev: u8, func: u8) -> Self {
        PciBdf {
            bus,
            dev,
            func,
            _pad: 0,
        }
    }
    /// Encodes BDF as a 16-bit value (bus<<8 | dev<<3 | func).
    pub const fn as_u16(self) -> u16 {
        ((self.bus as u16) << 8) | ((self.dev as u16) << 3) | (self.func as u16)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IOMMU DOMAIN
// ─────────────────────────────────────────────────────────────────────────────

/// IOMMU domain statistics.
pub struct DomainStats {
    pub mappings_created: AtomicU64,
    pub mappings_freed: AtomicU64,
    pub page_faults: AtomicU64,
    pub tlb_invalidations: AtomicU64,
}

impl DomainStats {
    const fn new() -> Self {
        DomainStats {
            mappings_created: AtomicU64::new(0),
            mappings_freed: AtomicU64::new(0),
            page_faults: AtomicU64::new(0),
            tlb_invalidations: AtomicU64::new(0),
        }
    }
}

/// Maximum number of disjoint coalesced free IOVA ranges tracked per domain (no heap).
const MAX_IOVA_FREE_RANGES: usize = 128;

/// Lock-protected coalescing IOVA allocator state for one IOMMU domain.
struct IovaPoolState {
    bump: u64,
    free: [Option<(u64, u64)>; MAX_IOVA_FREE_RANGES],
}

impl IovaPoolState {
    const fn new(iova_base: u64) -> Self {
        Self {
            bump: iova_base,
            free: [None; MAX_IOVA_FREE_RANGES],
        }
    }

    fn alloc(&mut self, size_aligned: u64, iova_limit: u64, page_size: u64) -> Option<u64> {
        if size_aligned == 0 || (size_aligned & (page_size - 1)) != 0 {
            return None;
        }

        // For multi-page allocations (>= 2 pages), prefer first-fit from the coalesced
        // free-list so repeated large NetGrant pool respawns reuse freed IOVAs immediately.
        // For single-page allocations, prefer `bump` while room remains so multi-page
        // `sys_dma_map` loops get contiguous IOVAs, falling back to free-list when `bump` fills.
        if size_aligned >= page_size.saturating_mul(2) {
            if let Some(addr) = self.alloc_from_freelist(size_aligned) {
                return Some(addr);
            }
        }

        if let Some(new_bump) = self.bump.checked_add(size_aligned) {
            if new_bump <= iova_limit {
                let addr = self.bump;
                self.bump = new_bump;
                return Some(addr);
            }
        }

        self.alloc_from_freelist(size_aligned)
    }

    fn alloc_from_freelist(&mut self, size_aligned: u64) -> Option<u64> {
        for idx in 0..MAX_IOVA_FREE_RANGES {
            let Some((base, len)) = self.free[idx] else {
                continue;
            };
            if len >= size_aligned {
                if len == size_aligned {
                    self.free[idx] = None;
                } else {
                    self.free[idx] = Some((base.checked_add(size_aligned)?, len - size_aligned));
                }
                return Some(base);
            }
        }
        None
    }

    fn free(&mut self, base: u64, size_aligned: u64, iova_base: u64, iova_limit: u64) -> bool {
        if size_aligned == 0 || base < iova_base {
            return false;
        }
        let Some(end) = base.checked_add(size_aligned) else {
            return false;
        };
        if end > iova_limit || end > self.bump {
            return false;
        }

        // Reject overlaps with already-free ranges (guards against double-free).
        let mut merged_base = base;
        let mut merged_end = end;
        for slot in self.free.iter_mut() {
            if let Some((fb, fl)) = *slot {
                let fe = fb.saturating_add(fl);
                if merged_base < fe && fb < merged_end {
                    return false;
                }
            }
        }

        // Iteratively coalesce with all adjacent free intervals.
        loop {
            let mut merged_any = false;
            for slot in self.free.iter_mut() {
                if let Some((fb, fl)) = *slot {
                    let fe = fb.saturating_add(fl);
                    if fe == merged_base {
                        merged_base = fb;
                        *slot = None;
                        merged_any = true;
                    } else if merged_end == fb {
                        merged_end = fe;
                        *slot = None;
                        merged_any = true;
                    }
                }
            }
            if !merged_any {
                break;
            }
        }

        // Reclaim top-of-bump space whenever the coalesced interval touches `self.bump`.
        if merged_end == self.bump {
            self.bump = merged_base;
            return true;
        }

        // Insert into an empty free-list slot (kept compact in low indices).
        if let Some(slot) = self.free.iter_mut().find(|s| s.is_none()) {
            *slot = Some((merged_base, merged_end - merged_base));
            true
        } else {
            false
        }
    }
}

/// An IOMMU domain.
#[repr(C, align(64))]
pub struct IommuDomain {
    /// Unique identifier.
    pub id: IommuDomainId,
    /// Domain type.
    pub domain_type: DomainType,
    /// Physical address of the IOMMU page table (PML4 or equivalent).
    pub page_table: AtomicU64,
    /// Active?
    pub active: AtomicBool,
    /// Number of attached devices.
    pub device_count: AtomicU32,
    /// BDF devices attached to this domain.
    devices: Mutex<[Option<PciBdf>; MAX_DEVICES_PER_DOMAIN]>,
    /// Statistics.
    pub stats: DomainStats,
    /// High-water mark of the IOVA bump counter in this domain.
    pub iova_counter: AtomicU64,
    /// Coalescing IOVA pool (protected against overflow & exhaustion across respawns).
    iova_pool: Mutex<IovaPoolState>,
    /// IOVA base of this domain.
    pub iova_base: u64,
    /// Max size of IOVA space.
    pub iova_limit: u64,
    _pad: [u8; 4],
}

impl IommuDomain {
    const fn new_identity() -> Self {
        IommuDomain {
            id: IDENTITY_DOMAIN_ID,
            domain_type: DomainType::Identity,
            page_table: AtomicU64::new(0),
            active: AtomicBool::new(true),
            device_count: AtomicU32::new(0),
            devices: Mutex::new([None; MAX_DEVICES_PER_DOMAIN]),
            stats: DomainStats::new(),
            iova_counter: AtomicU64::new(0),
            iova_pool: Mutex::new(IovaPoolState::new(0)),
            iova_base: 0,
            iova_limit: u64::MAX,
            _pad: [0u8; 4],
        }
    }

    pub fn new(
        id: IommuDomainId,
        domain_type: DomainType,
        iova_base: u64,
        iova_limit: u64,
    ) -> Self {
        IommuDomain {
            id,
            domain_type,
            page_table: AtomicU64::new(0),
            active: AtomicBool::new(false),
            device_count: AtomicU32::new(0),
            devices: Mutex::new([None; MAX_DEVICES_PER_DOMAIN]),
            stats: DomainStats::new(),
            iova_counter: AtomicU64::new(iova_base),
            iova_pool: Mutex::new(IovaPoolState::new(iova_base)),
            iova_base,
            iova_limit,
            _pad: [0u8; 4],
        }
    }

    /// Attaches a device to this domain (idempotent if `bdf` is already attached).
    pub fn attach_device(&self, bdf: PciBdf) -> Result<(), DmaError> {
        let mut devs = self.devices.lock();
        if devs.iter().any(|s| *s == Some(bdf)) {
            return Ok(());
        }
        if let Some(slot) = devs.iter_mut().find(|s| s.is_none()) {
            *slot = Some(bdf);
            self.device_count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        } else {
            Err(DmaError::OutOfMemory)
        }
    }

    /// Returns `true` if `bdf` is currently attached to this domain.
    pub fn contains_device(&self, bdf: PciBdf) -> bool {
        self.devices.lock().iter().any(|s| *s == Some(bdf))
    }

    /// Detaches a device.
    pub fn detach_device(&self, bdf: PciBdf) {
        let mut devs = self.devices.lock();
        for slot in devs.iter_mut() {
            if *slot == Some(bdf) {
                *slot = None;
                self.device_count.fetch_sub(1, Ordering::Relaxed);
                return;
            }
        }
    }

    /// Allocates a page-aligned IOVA range in this domain with coalescing reuse
    /// and strict overflow checking.
    pub fn alloc_iova(&self, size: usize) -> Option<IovaAddr> {
        use crate::memory::core::constants::PAGE_SIZE;
        if size == 0 {
            return None;
        }
        let size_aligned = (size as u64)
            .checked_add((PAGE_SIZE - 1) as u64)?
            & !((PAGE_SIZE - 1) as u64);
        let mut pool = self.iova_pool.lock();
        let addr = pool.alloc(size_aligned, self.iova_limit, PAGE_SIZE as u64)?;
        self.iova_counter.store(pool.bump, Ordering::Release);
        Some(IovaAddr::new(addr))
    }

    /// Releases a previously allocated IOVA range back to this domain's coalescing
    /// pool. Callers MUST complete hardware IOTLB invalidation BEFORE calling `free_iova`
    /// so no recycled IOVA can alias a stale hardware IOTLB entry.
    pub fn free_iova(&self, iova: IovaAddr, size: usize) -> bool {
        use crate::memory::core::constants::PAGE_SIZE;
        if size == 0 {
            return false;
        }
        let Some(size_aligned) = (size as u64)
            .checked_add((PAGE_SIZE - 1) as u64)
            .map(|v| v & !((PAGE_SIZE - 1) as u64))
        else {
            return false;
        };
        if (iova.as_u64() & ((PAGE_SIZE - 1) as u64)) != 0 {
            return false;
        }
        let mut pool = self.iova_pool.lock();
        let ok = pool.free(iova.as_u64(), size_aligned, self.iova_base, self.iova_limit);
        if ok {
            self.iova_counter.store(pool.bump, Ordering::Release);
        }
        ok
    }

    /// Returns the physical address of the IOMMU page table.
    pub fn page_table_phys(&self) -> Option<PhysAddr> {
        let p = self.page_table.load(Ordering::Acquire);
        if p == 0 {
            None
        } else {
            Some(PhysAddr::new(p))
        }
    }

    /// Sets the page table (unsafe — must be called from IOMMU init).
    ///
    /// # Safety
    /// `phys` must point to a valid IOMMU page table aligned on PAGE_SIZE.
    pub unsafe fn set_page_table(&self, phys: PhysAddr) {
        self.page_table.store(phys.as_u64(), Ordering::Release);
    }

    pub fn activate(&self) {
        self.active.store(true, Ordering::Release);
    }
    pub fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
    }
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL DOMAIN TABLE
// ─────────────────────────────────────────────────────────────────────────────

pub struct IommuDomainTable {
    domains: Mutex<IommuDomainTableInner>,
    count: AtomicU32,
}

struct IommuDomainTableInner {
    slots: [Option<IommuDomain>; MAX_DOMAINS],
}

// SAFETY: IommuDomainTable is protected by Mutex.
unsafe impl Sync for IommuDomainTable {}
unsafe impl Send for IommuDomainTable {}

impl Default for IommuDomainTable {
    fn default() -> Self {
        Self::new()
    }
}

impl IommuDomainTable {
    const fn new() -> Self {
        const EMPTY_DOMAIN_SLOT: Option<IommuDomain> = None;

        IommuDomainTable {
            domains: Mutex::new(IommuDomainTableInner {
                slots: [EMPTY_DOMAIN_SLOT; MAX_DOMAINS],
            }),
            count: AtomicU32::new(0),
        }
    }

    /// Initializes the identity domain (idempotent).
    pub fn init(&self) {
        let mut inner = self.domains.lock();
        if inner.slots[0].is_none() {
            inner.slots[0] = Some(IommuDomain::new_identity());
            self.count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Creates a new translated domain.
    pub fn create_domain(
        &self,
        domain_type: DomainType,
        iova_base: u64,
        iova_limit: u64,
    ) -> Result<IommuDomainId, DmaError> {
        let mut inner = self.domains.lock();
        if self.count.load(Ordering::Relaxed) >= MAX_DOMAINS as u32 {
            return Err(DmaError::OutOfMemory);
        }

        // Reusing the slot index as DomainId guarantees a bounded and recyclable
        // identifier, compatible with static tables indexed by domain_id.
        let (slot_idx, slot) = inner
            .slots
            .iter_mut()
            .enumerate()
            .skip(1)
            .find(|(_, slot)| slot.is_none())
            .ok_or(DmaError::OutOfMemory)?;

        let id = IommuDomainId(slot_idx as u32);
        *slot = Some(IommuDomain::new(id, domain_type, iova_base, iova_limit));
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(id)
    }

    /// Destroys a translated domain and frees its slot for reuse.
    pub fn destroy_domain(&self, id: IommuDomainId) -> bool {
        if id == IDENTITY_DOMAIN_ID || id.0 as usize >= MAX_DOMAINS {
            return false;
        }

        let mut inner = self.domains.lock();
        let Some(slot) = inner.slots.get_mut(id.0 as usize) else {
            return false;
        };
        if slot.is_none() {
            return false;
        }

        *slot = None;
        self.count.fetch_sub(1, Ordering::Relaxed);
        true
    }

    /// Read-only access to a domain.
    pub fn with_domain<T, F: FnOnce(&IommuDomain) -> T>(
        &self,
        id: IommuDomainId,
        f: F,
    ) -> Option<T> {
        let inner = self.domains.lock();
        for dom in inner.slots.iter().flatten() {
            if dom.id == id {
                return Some(f(dom));
            }
        }
        None
    }

    /// Mutable access to a domain (for initialization).
    pub fn with_domain_mut<T, F: FnOnce(&mut IommuDomain) -> T>(
        &self,
        id: IommuDomainId,
        f: F,
    ) -> Option<T> {
        let mut inner = self.domains.lock();
        for dom in inner.slots.iter_mut().flatten() {
            if dom.id == id {
                return Some(f(dom));
            }
        }
        None
    }

    /// Looks up the owning domain for PCI device `bdf`, preferring an active
    /// domain with a table over a fallback `Blocked` domain.
    pub fn find_domain_for_bdf(&self, bdf: PciBdf) -> Option<IommuDomainId> {
        let inner = self.domains.lock();
        let mut fallback: Option<IommuDomainId> = None;
        for dom in inner.slots.iter().flatten() {
            if dom.contains_device(bdf) {
                if matches!(dom.domain_type, DomainType::Translated | DomainType::Confined) && dom.is_active() {
                    return Some(dom.id);
                }
                if fallback.is_none() {
                    fallback = Some(dom.id);
                }
            }
        }
        fallback
    }

    pub fn domain_count(&self) -> u32 {
        self.count.load(Ordering::Relaxed)
    }
}

pub static IOMMU_DOMAINS: IommuDomainTable = IommuDomainTable::new();

/// Serializes concurrent SLPT page-table tree mutations (map/unmap/RMRR) across CPUs
/// without holding `IOMMU_DOMAINS` during buddy frame allocation or VT-d MMIO invalidation.
pub static SLPT_MUTATION_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod iova_pool_tests {
    use super::*;

    #[test]
    fn iova_pool_recycles_2000_netgrant_respawns_without_exhaustion() {
        // 16 MiB window: without recycling, 2 MiB/respawn exhausts after 8 cycles.
        let base = 0x0001_0000_0000u64;
        let limit = base + 16 * 1024 * 1024;
        let dom = IommuDomain::new(IommuDomainId(2), DomainType::Translated, base, limit);

        for cycle in 0..2000usize {
            let rx = dom.alloc_iova(1024 * 1024).expect("RX 1 MiB alloc must succeed");
            let tx = dom.alloc_iova(1024 * 1024).expect("TX 1 MiB alloc must succeed");
            let ring = dom.alloc_iova(16 * 1024).expect("ring 16 KiB alloc must succeed");

            assert!(rx.as_u64() >= base && rx.as_u64() + 1024 * 1024 <= limit);
            assert!(tx.as_u64() >= base && tx.as_u64() + 1024 * 1024 <= limit);
            assert!(ring.as_u64() >= base && ring.as_u64() + 16 * 1024 <= limit);
            // Disjointness check
            assert!(rx.as_u64() + 1024 * 1024 <= tx.as_u64() || tx.as_u64() + 1024 * 1024 <= rx.as_u64());

            // Alternate release orders to stress out-of-order coalescing & top-of-bump reclaim.
            if cycle % 2 == 0 {
                assert!(dom.free_iova(rx, 1024 * 1024));
                assert!(dom.free_iova(ring, 16 * 1024));
                assert!(dom.free_iova(tx, 1024 * 1024));
            } else {
                assert!(dom.free_iova(ring, 16 * 1024));
                assert!(dom.free_iova(tx, 1024 * 1024));
                assert!(dom.free_iova(rx, 1024 * 1024));
            }
            // Double-free MUST be rejected.
            assert!(!dom.free_iova(rx, 1024 * 1024));
        }

        // After full free + coalescing, the entire 16 MiB window must be contiguous again.
        let whole = dom.alloc_iova(16 * 1024 * 1024).expect("full 16 MiB coalesced reclaim");
        assert_eq!(whole.as_u64(), base);
        assert!(dom.alloc_iova(4096).is_none());
        assert!(dom.free_iova(whole, 16 * 1024 * 1024));
    }

    #[test]
    fn iova_pool_preserves_contiguous_single_page_runs_and_guards_overflow() {
        let base = 0x0001_0000_0000u64;
        let limit = base + 1024 * 1024;
        let dom = IommuDomain::new(IommuDomainId(3), DomainType::Translated, base, limit);

        // Create a 1-page hole, then verify a 4-page sys_dma_map single-page sequence is still contiguous.
        let p0 = dom.alloc_iova(4096).unwrap();
        let p1 = dom.alloc_iova(4096).unwrap();
        assert!(dom.free_iova(p0, 4096));

        let mut prev = dom.alloc_iova(4096).unwrap().as_u64();
        for _ in 0..3 {
            let next = dom.alloc_iova(4096).unwrap().as_u64();
            assert_eq!(next, prev + 4096, "single-page sequence must stay contiguous");
            prev = next;
        }
        assert!(dom.alloc_iova(0).is_none());
        assert!(dom.alloc_iova(usize::MAX).is_none());
        assert!(!dom.free_iova(IovaAddr::new(base + 1), 4096));
        assert!(dom.free_iova(p1, 4096));
    }
}

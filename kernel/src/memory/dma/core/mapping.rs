// kernel/src/memory/dma/core/mapping.rs
//
// DMA mapping — translates physical addresses to IOVA (I/O Virtual Address)
// for DMA transfers with or without IOMMU.
//
// LAYER 0 — zero external dependencies.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::types::PhysAddr;
use crate::memory::dma::core::descriptor::SgEntry;
use crate::memory::dma::core::types::{
    DmaDirection, DmaError, DmaMapFlags, IommuDomainId, IovaAddr,
};

// ─────────────────────────────────────────────────────────────────────────────
// IOVA ADDRESS SPACE
// ─────────────────────────────────────────────────────────────────────────────

/// Base of IOVA space (identical to phys in passthrough mode).
const IOVA_BASE: u64 = 0x0001_0000_0000; // By convention: beyond 4 GiB
const IOVA_SIZE: u64 = 0x0010_0000_0000; // 64 GiB of IOVA space

/// Name of legacy DMA zone (< 16 MiB).
const DMA16_LIMIT: u64 = 16 * 1024 * 1024;
const DMA32_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

// ─────────────────────────────────────────────────────────────────────────────
// MAPPING DESCRIPTOR
// ─────────────────────────────────────────────────────────────────────────────

/// An active DMA mapping (physical -> IOVA).
#[repr(C, align(32))]
pub struct DmaMapping {
    /// Physical source address of the mapping.
    pub phys_base: PhysAddr,
    /// IOVA allocated for this mapping.
    pub iova_base: IovaAddr,
    /// Mapping size in bytes (multiple of PAGE_SIZE).
    pub size: usize,
    /// Transfer direction.
    pub direction: DmaDirection,
    /// Applied flags.
    pub flags: DmaMapFlags,
    /// Owning IOMMU domain.
    pub domain: IommuDomainId,
    /// Reference count (for shared persistent buffers).
    ref_count: AtomicUsize,
    /// Reserved.
    _pad: [u8; 4],
}

impl DmaMapping {
    fn new(
        phys_base: PhysAddr,
        iova_base: IovaAddr,
        size: usize,
        direction: DmaDirection,
        flags: DmaMapFlags,
        domain: IommuDomainId,
    ) -> Self {
        DmaMapping {
            phys_base,
            iova_base,
            size,
            direction,
            flags,
            domain,
            ref_count: AtomicUsize::new(1),
            _pad: [0u8; 4],
        }
    }

    #[inline]
    pub fn iova_end(&self) -> IovaAddr {
        IovaAddr::new(self.iova_base.as_u64() + self.size as u64)
    }
    #[inline]
    pub fn phys_end(&self) -> PhysAddr {
        PhysAddr::new(self.phys_base.as_u64() + self.size as u64)
    }
    #[inline]
    pub fn inc_ref(&self) -> usize {
        self.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }
    #[inline]
    pub fn dec_ref(&self) -> usize {
        self.ref_count.fetch_sub(1, Ordering::Release) - 1
    }
    #[inline]
    pub fn ref_count(&self) -> usize {
        self.ref_count.load(Ordering::Relaxed)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IOVA ALLOCATOR (SIMPLE BUMP POINTER)
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of concurrent DMA mappings.
pub const MAX_DMA_MAPPINGS: usize = 4096;

struct IovaAllocatorInner {
    /// Next available IOVA (bump pointer, page-aligned).
    next: u64,
    /// Active mappings (flat table, O(n) but sufficient for boot).
    /// After IOMMU activation, IOMMU trees will be used.
    active: [Option<DmaMapping>; MAX_DMA_MAPPINGS],
    count: usize,
}

pub struct IovaAllocator {
    inner: Mutex<IovaAllocatorInner>,
    /// Passthrough mode: no IOMMU translation (IOVA == PhysAddr).
    passthrough: AtomicUsize, // 0=IOMMU active, 1=passthrough
    stats_allocs: AtomicU64,
    stats_frees: AtomicU64,
    stats_bytes: AtomicU64,
}

// SAFETY: IovaAllocator is protected by Mutex.
unsafe impl Sync for IovaAllocator {}
unsafe impl Send for IovaAllocator {}

/// Translates a `(DmaDirection, DmaMapFlags)` pair into strict Intel VT-d SLPT
/// leaf `(read, write)` permissions (device perspective).
#[inline]
pub const fn dma_direction_to_slpt_perms(
    direction: DmaDirection,
    flags: DmaMapFlags,
) -> Option<(bool, bool)> {
    let (mut read, mut write) = match direction {
        // CPU -> Device (TX): device reads RAM only.
        DmaDirection::ToDevice => (true, false),
        // Device -> CPU (RX): device writes RAM only.
        DmaDirection::FromDevice => (false, true),
        // Rings / descriptors / bidirectional buffers.
        DmaDirection::Bidirection => (true, true),
        DmaDirection::None => return None,
    };
    if (flags.0 & DmaMapFlags::READ_ONLY.0) != 0 {
        write = false;
    }
    if (flags.0 & DmaMapFlags::WRITE_ONLY.0) != 0 {
        read = false;
    }
    if !read && !write {
        None
    } else {
        Some((read, write))
    }
}

impl IovaAllocator {
    const fn new() -> Self {
        const EMPTY_MAPPING: Option<DmaMapping> = None;

        IovaAllocator {
            inner: Mutex::new(IovaAllocatorInner {
                next: IOVA_BASE,
                active: [EMPTY_MAPPING; MAX_DMA_MAPPINGS],
                count: 0,
            }),
            passthrough: AtomicUsize::new(1), // passthrough by default (before IOMMU init)
            stats_allocs: AtomicU64::new(0),
            stats_frees: AtomicU64::new(0),
            stats_bytes: AtomicU64::new(0),
        }
    }

    /// Enables IOMMU mode (disables passthrough).
    pub fn enable_iommu(&self) {
        self.passthrough.store(0, Ordering::Release);
    }
    pub fn is_passthrough(&self) -> bool {
        self.passthrough.load(Ordering::Acquire) != 0
    }

    /// Maps `phys` -> IOVA of `size` bytes.
    ///
    /// - In passthrough mode: IOVA == phys (no actual allocation).
    /// - In IOMMU mode with an active `DomainType::Translated` domain that has a real SLPT
    ///   (and without `BYPASS_IOMMU`): allocates an IOVA strictly inside the domain's window,
    ///   rejects protected Kernel A/SSR/Pool R3 physical ranges, populates every 4 KiB SLPT leaf
    ///   with direction-enforced `(R, W)` permissions, and flushes IOTLB if `CAP.CM == 1`.
    pub fn map(
        &self,
        phys: PhysAddr,
        size: usize,
        direction: DmaDirection,
        flags: DmaMapFlags,
        domain: IommuDomainId,
    ) -> Result<IovaAddr, DmaError> {
        use crate::memory::dma::iommu::domain::{
            DomainType, IDENTITY_DOMAIN_ID, IOMMU_DOMAINS, SLPT_MUTATION_LOCK,
        };
        use crate::memory::dma::iommu::intel_vtd::{
            is_phys_range_protected_from_device_dma, INTEL_VTD,
        };
        use crate::memory::dma::iommu::page_table::{
            iommu_map_levels, iommu_unmap_levels, BuddyIommuFrameAlloc,
        };

        // Validate alignment & size.
        if size == 0 {
            return Err(DmaError::InvalidParams);
        }
        let size_aligned = (size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);

        // Zone constraints.
        if flags.contains(DmaMapFlags::DMA16) && phys.as_u64() >= DMA16_LIMIT {
            return Err(DmaError::WrongZone);
        }
        if flags.contains(DmaMapFlags::DMA32) && phys.as_u64() >= DMA32_LIMIT {
            return Err(DmaError::WrongZone);
        }

        if self.is_passthrough() {
            // Passthrough mode: IOVA = PhysAddr directly.
            let iova = IovaAddr::new(phys.as_u64());
            self.stats_allocs.fetch_add(1, Ordering::Relaxed);
            self.stats_bytes
                .fetch_add(size_aligned as u64, Ordering::Relaxed);
            return Ok(iova);
        }

        let translated_slpt = if flags.contains(DmaMapFlags::BYPASS_IOMMU) {
            None
        } else {
            IOMMU_DOMAINS.with_domain(domain, |d| {
                let has_table = matches!(d.domain_type, DomainType::Translated | DomainType::Confined);
                has_table.then(|| (d.is_active(), d.page_table_phys(), d.iova_limit != 0))
            })
            .flatten()
        };
        let is_confined = IOMMU_DOMAINS.with_domain(domain, |d| d.domain_type == DomainType::Confined);
        if is_confined.is_none() && domain != IDENTITY_DOMAIN_ID {
            return Err(DmaError::InvalidParams);
        }

        // Enforce strict SLPT invariants when mapping into a Translated domain with a real SLPT.
        let mut slpt_root_to_map: Option<(PhysAddr, bool, bool)> = None;
        let mut domain_iova: Option<IovaAddr> = None;

        if let Some((active, slpt_opt, has_window)) = translated_slpt {
            if !active {
                return Err(DmaError::IommuFault);
            }
            if let Some(slpt_root) = slpt_opt {
                if (phys.as_u64() & (PAGE_SIZE as u64 - 1)) != 0 {
                    return Err(DmaError::MisalignedBuffer);
                }
                if is_phys_range_protected_from_device_dma(phys.as_u64(), size_aligned as u64) {
                    return Err(DmaError::IommuFault);
                }
                let (read, write) =
                    dma_direction_to_slpt_perms(direction, flags).ok_or(DmaError::InvalidParams)?;
                if has_window {
                    let allocated = IOMMU_DOMAINS
                        .with_domain(domain, |d| d.alloc_iova(size_aligned))
                        .flatten()
                        .ok_or(DmaError::OutOfMemory)?;
                    domain_iova = Some(allocated);
                }
                slpt_root_to_map = Some((slpt_root, read, write));
            }
        }

        let iova = {
            let mut inner = self.inner.lock();
            if inner.count >= MAX_DMA_MAPPINGS {
                drop(inner);
                if let Some(allocated) = domain_iova {
                    let _ = IOMMU_DOMAINS.with_domain(domain, |d| {
                        d.free_iova(allocated, size_aligned);
                    });
                }
                return Err(DmaError::OutOfMemory);
            }

            if let Some(allocated) = domain_iova {
                allocated
            } else if flags.contains(DmaMapFlags::BYPASS_IOMMU) || is_confined == Some(true) {
                IovaAddr::new(phys.as_u64())
            } else {
                let next_end = inner.next.checked_add(size_aligned as u64).ok_or(DmaError::OutOfMemory)?;
                if next_end >= IOVA_BASE + IOVA_SIZE {
                    return Err(DmaError::OutOfMemory);
                }
                let allocated = IovaAddr::new(inner.next);
                inner.next = next_end;
                allocated
            }
        };

        // Populate every 4 KiB page in the hardware SLPT before exposing the mapping.
        if let Some((slpt_root, read, write)) = slpt_root_to_map {
            let levels = INTEL_VTD.slpt_levels();
            let snoop = INTEL_VTD.snoop_control_supported();
            let page_count = size_aligned / PAGE_SIZE;

            let _slpt_guard = SLPT_MUTATION_LOCK.lock();
            let mut alloc = BuddyIommuFrameAlloc;
            let mut mapped_pages = 0usize;

            while mapped_pages < page_count {
                let off = (mapped_pages * PAGE_SIZE) as u64;
                let page_iova = IovaAddr::new(iova.as_u64() + off);
                let page_phys = PhysAddr::new(phys.as_u64() + off);
                // SAFETY: `slpt_root` is a valid buddy-allocated SLPT root in the kernel physmap;
                // serialized by `SLPT_MUTATION_LOCK`.
                let res = unsafe {
                    iommu_map_levels(
                        slpt_root,
                        levels,
                        page_iova,
                        page_phys,
                        read,
                        write,
                        snoop,
                        &mut alloc,
                    )
                };
                if let Err(err) = res {
                    for rb in 0..mapped_pages {
                        let rb_iova = IovaAddr::new(iova.as_u64() + (rb * PAGE_SIZE) as u64);
                        // SAFETY: rolling back pages mapped earlier in this loop under `SLPT_MUTATION_LOCK`.
                        let _ = unsafe { iommu_unmap_levels(slpt_root, levels, rb_iova) };
                    }
                    drop(_slpt_guard);
                    if let Some(allocated) = domain_iova {
                        let _ = IOMMU_DOMAINS.with_domain(domain, |d| {
                            d.free_iova(allocated, size_aligned);
                        });
                    }
                    return Err(err);
                }
                mapped_pages += 1;
            }
            drop(_slpt_guard);

            // Flush hardware write buffers if CAP.RWBF == 1 (Intel VT-d 5.2 §6.8).
            INTEL_VTD.flush_write_buffers_if_required();

            // Under Intel VT-d Caching Mode (`CAP.CM == 1`, e.g. QEMU `caching-mode=on`),
            // negative (Not-Present) entries may be cached in the IOTLB and must be flushed
            // after transitioning leaf entries from Not-Present -> Present.
            if INTEL_VTD.caching_mode_active() {
                // SAFETY: CPL 0; hardware IOTLB flush for validated translated domain.
                unsafe {
                    INTEL_VTD.flush_iotlb_for_iommu_domain(domain, iova.as_u64());
                }
            }
            let _ = IOMMU_DOMAINS.with_domain(domain, |d| {
                d.stats.mappings_created.fetch_add(1, Ordering::Relaxed);
            });
        }

        // Record active mapping in the table.
        let mut inner = self.inner.lock();
        let Some(slot) = inner.active.iter_mut().find(|s| s.is_none()) else {
            drop(inner);
            if let Some((slpt_root, _, _)) = slpt_root_to_map {
                let levels = INTEL_VTD.slpt_levels();
                let _slpt_guard = SLPT_MUTATION_LOCK.lock();
                for p in 0..(size_aligned / PAGE_SIZE) {
                    let page_iova = IovaAddr::new(iova.as_u64() + (p * PAGE_SIZE) as u64);
                    // SAFETY: rolling back freshly mapped pages after slot-table exhaustion.
                    let _ = unsafe { iommu_unmap_levels(slpt_root, levels, page_iova) };
                }
                drop(_slpt_guard);
                INTEL_VTD.flush_write_buffers_if_required();
                // SAFETY: CPL 0; flush IOTLB after rollback unmap.
                unsafe {
                    INTEL_VTD.flush_iotlb_for_iommu_domain(domain, iova.as_u64());
                }
            }
            if let Some(allocated) = domain_iova {
                let _ = IOMMU_DOMAINS.with_domain(domain, |d| {
                    d.free_iova(allocated, size_aligned);
                });
            }
            return Err(DmaError::OutOfMemory);
        };
        *slot = Some(DmaMapping::new(
            phys,
            iova,
            size_aligned,
            direction,
            flags,
            domain,
        ));
        inner.count += 1;
        drop(inner);

        self.stats_allocs.fetch_add(1, Ordering::Relaxed);
        self.stats_bytes
            .fetch_add(size_aligned as u64, Ordering::Relaxed);
        Ok(iova)
    }

    /// Revokes an IOVA mapping: clears every 4 KiB SLPT leaf, flushes CPU cache lines if
    /// `ECAP.C == 0`, executes synchronous hardware VT-d IOTLB invalidation, and ONLY THEN
    /// recycles the IOVA range back to the domain so callers can safely free physical frames
    /// without DMA use-after-free or IOVA aliasing.
    pub fn unmap(&self, iova: IovaAddr, domain: IommuDomainId) -> Result<(), DmaError> {
        use crate::memory::dma::iommu::domain::{DomainType, IOMMU_DOMAINS, SLPT_MUTATION_LOCK};
        use crate::memory::dma::iommu::intel_vtd::INTEL_VTD;
        use crate::memory::dma::iommu::page_table::iommu_unmap_levels;

        if self.is_passthrough() {
            self.stats_frees.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }

        let removed = {
            let mut inner = self.inner.lock();
            let mut found = None;
            for slot in inner.active.iter_mut() {
                if let Some(ref m) = slot {
                    if m.iova_base == iova && m.domain == domain {
                        let rc = m.dec_ref();
                        if rc == 0 {
                            let info = (m.iova_base, m.size, m.flags, m.domain);
                            *slot = None;
                            inner.count -= 1;
                            found = Some(Some(info));
                        } else {
                            found = Some(None);
                        }
                        break;
                    }
                }
            }
            found
        };

        let Some(entry_opt) = removed else {
            return Err(DmaError::InvalidParams);
        };
        let Some((m_iova, m_size, m_flags, m_domain)) = entry_opt else {
            return Ok(());
        };

        let slpt_root = if m_flags.contains(DmaMapFlags::BYPASS_IOMMU) {
            None
        } else {
            IOMMU_DOMAINS
                .with_domain(m_domain, |d| {
                    let has_table = matches!(d.domain_type, DomainType::Translated | DomainType::Confined);
                    d.page_table_phys().filter(|_| has_table)
                })
                .flatten()
        };

        if let Some(slpt_root) = slpt_root {
            let levels = INTEL_VTD.slpt_levels();
            let page_count = m_size / PAGE_SIZE;

            // Step 1: Clear every SLPT leaf entry (+ clflush if ECAP.C == 0).
            let _slpt_guard = SLPT_MUTATION_LOCK.lock();
            for p in 0..page_count {
                let page_iova = IovaAddr::new(m_iova.as_u64() + (p * PAGE_SIZE) as u64);
                // SAFETY: `slpt_root` is a valid SLPT root in the kernel physmap; serialized.
                let _ = unsafe { iommu_unmap_levels(slpt_root, levels, page_iova) };
            }
            drop(_slpt_guard);

            // Step 2: Flush write buffers (CAP.RWBF) + synchronous hardware IOTLB invalidation
            // BEFORE releasing the IOVA range or returning so RAM cannot suffer DMA UAF.
            INTEL_VTD.flush_write_buffers_if_required();
            // SAFETY: CPL 0; domain-selective context & IOTLB invalidation for translated domain.
            unsafe {
                INTEL_VTD.flush_iotlb_for_iommu_domain(m_domain, m_iova.as_u64());
            }

            let _ = IOMMU_DOMAINS.with_domain(m_domain, |d| {
                if d.iova_limit != 0 {
                    d.free_iova(m_iova, m_size);
                }
                d.stats.mappings_freed.fetch_add(1, Ordering::Relaxed);
                d.stats.tlb_invalidations.fetch_add(1, Ordering::Relaxed);
            });
        } else {
            // SAFETY: CPL 0; flush_iotlb_domain verifies its own VT-d guard.
            unsafe {
                INTEL_VTD.flush_iotlb_domain(m_domain.0 as u16, m_iova.as_u64());
            }
        }

        self.stats_frees.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Maps a scatter-gather list into contiguous IOVA.
    pub fn map_sg(
        &self,
        entries: &[SgEntry],
        direction: DmaDirection,
        flags: DmaMapFlags,
        domain: IommuDomainId,
        out_iovas: &mut [IovaAddr],
    ) -> Result<usize, DmaError> {
        if entries.len() > out_iovas.len() {
            return Err(DmaError::InvalidParams);
        }
        let mut mapped = 0usize;
        for (entry, iova_out) in entries.iter().zip(out_iovas.iter_mut()) {
            if entry.is_empty() {
                break;
            }
            let iova = self.map(entry.phys, entry.len as usize, direction, flags, domain)?;
            *iova_out = iova;
            mapped += 1;
        }
        Ok(mapped)
    }

    /// Synchronizes CPU cache for a mapping (for_cpu or for_device).
    ///
    /// On x86_64 with coherent DMA (Intel / AMD-Vi): no-op.
    /// On ARM/RISC-V: would call cache flush instructions.
    #[inline]
    pub fn sync_for_cpu(&self, _iova: IovaAddr, _size: usize) {
        // x86_64: coherent cache with DMA — no action required.
        // A memory fence suffices for ordered visibility.
        core::sync::atomic::fence(Ordering::Acquire);
    }

    #[inline]
    pub fn sync_for_device(&self, _iova: IovaAddr, _size: usize) {
        core::sync::atomic::fence(Ordering::Release);
    }

    /// IOVA allocator statistics.
    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.stats_allocs.load(Ordering::Relaxed),
            self.stats_frees.load(Ordering::Relaxed),
            self.stats_bytes.load(Ordering::Relaxed),
        )
    }
}

/// Global IOVA allocator (system).
pub static IOVA_ALLOCATOR: IovaAllocator = IovaAllocator::new();

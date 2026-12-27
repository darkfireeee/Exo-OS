//! All the units together: a device in its domain, and out of it.

use core::sync::atomic::{compiler_fence, AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::types::PhysAddr;
use crate::memory::dma::core::types::{DmaError, IommuDomainId};
use crate::memory::dma::iommu::page_table::{slpt_levels_for_aw, SLPT_LEVELS_39BIT};
use super::dmar::{DmarDrhdEntry, DmarRmrrRegion, MAX_DRHD, MAX_RMRR};
use super::regs::{VTD_PASSTHROUGH_DOMAIN_ID, VTD_TRANSLATED_DID_OFFSET, VtdHardwareFault, vtd_regs};
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::tables::VTD_CONTEXT_LOCK;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::tables::ensure_context_table_for_bus;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::tables::lookup_context_table_for_bus;
use super::tables::{ContextEntry, vtd_clflush_if_incoherent};
use super::unit::DmarUnit;

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL VT-d MANAGER
// ─────────────────────────────────────────────────────────────────────────────

pub struct IntelVtd {
    pub(super) units: [DmarUnit; MAX_DRHD],
    pub(super) count: AtomicU32,
    pub(super) initialized: AtomicBool,
    pub(super) rmrrs: Mutex<[Option<DmarRmrrRegion>; MAX_RMRR]>,
    pub(super) rmrr_count: AtomicU32,
    manual_fault_capture: AtomicBool,
}

// SAFETY: access protected by AtomicBool/Mutex + init order (single-threaded init).
unsafe impl Sync for IntelVtd {}
unsafe impl Send for IntelVtd {}

impl IntelVtd {
    pub(super) const fn new() -> Self {
        IntelVtd {
            units: [
                DmarUnit::new_uninit(),
                DmarUnit::new_uninit(),
                DmarUnit::new_uninit(),
                DmarUnit::new_uninit(),
                DmarUnit::new_uninit(),
                DmarUnit::new_uninit(),
                DmarUnit::new_uninit(),
                DmarUnit::new_uninit(),
            ],
            count: AtomicU32::new(0),
            initialized: AtomicBool::new(false),
            rmrrs: Mutex::new([None; MAX_RMRR]),
            rmrr_count: AtomicU32::new(0),
            manual_fault_capture: AtomicBool::new(false),
        }
    }

    /// Registers a hardware DRHD unit together with its ACPI segment/scope metadata.
    ///
    /// # Safety
    /// Called from the ACPI DMAR parser, before `global_init()`.
    pub unsafe fn register_drhd_with_meta(
        &self,
        mmio_base: u64,
        mmio_size: u64,
        drhd: &DmarDrhdEntry,
    ) -> Result<(), DmaError> {
        let idx = self.count.load(Ordering::Relaxed) as usize;
        if idx >= MAX_DRHD {
            return Err(DmaError::OutOfMemory);
        }

        let unit_ptr = &self.units[idx] as *const DmarUnit as *mut DmarUnit;
        (*unit_ptr).init(mmio_base, mmio_size);
        (*unit_ptr).set_scope_metadata(drhd);
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Flushes hardware write buffers across all DRHD units that advertise `CAP.RWBF == 1`
    /// (Intel VT-d 5.2 §6.8). No-op when VT-d is uninitialized or `CAP.RWBF == 0`.
    pub fn flush_write_buffers_if_required(&self) {
        if !self.is_initialized() {
            return;
        }
        let count = self.unit_count().min(MAX_DRHD);
        for i in 0..count {
            let unit = &self.units[i];
            if unit.initialized.load(Ordering::Acquire) && unit.requires_write_buffer_flush() {
                // SAFETY: unit is mapped and initialized; `GCMD.WBF` preserves persistent GSTS bits.
                unsafe {
                    unit.flush_write_buffers();
                }
            }
        }
    }

    /// Registers a validated ACPI RMRR region discovered in the DMAR table.
    pub fn register_rmrr(&self, region: DmarRmrrRegion) -> Result<(), DmaError> {
        let mut table = self.rmrrs.lock();
        let idx = self.rmrr_count.load(Ordering::Relaxed) as usize;
        if idx >= MAX_RMRR {
            return Err(DmaError::OutOfMemory);
        }
        table[idx] = Some(region);
        self.rmrr_count.store((idx + 1) as u32, Ordering::Release);
        Ok(())
    }

    /// Number of ACPI RMRR regions parsed from DMAR.
    pub fn rmrr_count(&self) -> usize {
        self.rmrr_count.load(Ordering::Acquire) as usize
    }

    /// Copies all registered ACPI RMRR regions whose Device Scope matches `(segment, bus, dev, func)`.
    pub fn matching_rmrrs_for_bdf(
        &self,
        segment: u16,
        bus: u8,
        dev: u8,
        func: u8,
    ) -> ([Option<DmarRmrrRegion>; MAX_RMRR], usize) {
        let table = self.rmrrs.lock();
        let total = (self.rmrr_count.load(Ordering::Acquire) as usize).min(MAX_RMRR);
        let mut out = [None; MAX_RMRR];
        let mut found = 0usize;
        for i in 0..total {
            if let Some(region) = table[i] {
                if region.matches_bdf(segment, bus, dev, func) {
                    out[found] = Some(region);
                    found += 1;
                }
            }
        }
        (out, found)
    }

    /// Globally initializes VT-d (after registering all DRHDs and RMRRs).
    ///
    /// # Safety
    /// Called only once at boot.
    pub unsafe fn global_init(&self) {
        self.initialized.store(true, Ordering::Release);
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    pub fn unit_count(&self) -> usize {
        self.count.load(Ordering::Relaxed) as usize
    }

    /// Returns the highest `AW` (`1` = 39-bit 3-level, `2` = 48-bit 4-level) supported by
    /// EVERY initialized DRHD unit, defaulting to `1` (39-bit) when no units are present.
    pub fn preferred_aw(&self) -> u8 {
        let count = self.unit_count().min(MAX_DRHD);
        if count == 0 {
            return 1;
        }
        let mut aw = 2u8;
        for i in 0..count {
            let u = &self.units[i];
            if u.initialized.load(Ordering::Acquire) {
                aw = aw.min(u.preferred_aw());
            }
        }
        aw.max(1)
    }

    /// Returns SLPT paging depth (`3` for `AW=1` / 39-bit, `4` for `AW=2` / 48-bit).
    #[inline]
    pub fn slpt_levels(&self) -> u8 {
        slpt_levels_for_aw(self.preferred_aw()).unwrap_or(SLPT_LEVELS_39BIT)
    }

    /// Returns `true` iff ALL initialized DRHD units support `ECAP.SC` (Snoop Control).
    pub fn snoop_control_supported(&self) -> bool {
        let count = self.unit_count().min(MAX_DRHD);
        if count == 0 {
            return false;
        }
        for i in 0..count {
            let u = &self.units[i];
            if u.initialized.load(Ordering::Acquire) && !u.supports_snoop_control() {
                return false;
            }
        }
        true
    }

    /// Returns `true` iff ALL initialized DRHD units report coherent page walks (`ECAP.C == 1`).
    pub fn all_units_coherent(&self) -> bool {
        let count = self.unit_count().min(MAX_DRHD);
        if count == 0 {
            return true;
        }
        for i in 0..count {
            let u = &self.units[i];
            if u.initialized.load(Ordering::Acquire) && !u.is_coherent() {
                return false;
            }
        }
        true
    }

    /// Returns `true` if ANY initialized DRHD sets `CAP.CM == 1` (not-present entries may be cached).
    pub fn caching_mode_active(&self) -> bool {
        let count = self.unit_count().min(MAX_DRHD);
        for i in 0..count {
            let u = &self.units[i];
            if u.initialized.load(Ordering::Acquire) && u.caching_mode() {
                return true;
            }
        }
        false
    }

    /// Minimum `CAP.ND` domain capacity across all initialized DRHD units.
    pub fn max_domains(&self) -> u32 {
        let count = self.unit_count().min(MAX_DRHD);
        if count == 0 {
            return 256;
        }
        let mut cap_min = u32::MAX;
        for i in 0..count {
            let u = &self.units[i];
            if u.initialized.load(Ordering::Acquire) {
                cap_min = cap_min.min(u.max_domains());
            }
        }
        if cap_min == u32::MAX {
            256
        } else {
            cap_min
        }
    }

    /// Converts a software `IommuDomainId` (`>= 1`) into a hardware VT-d Domain ID (`>= 2`)
    /// guaranteed never to collide with `0` or `VTD_PASSTHROUGH_DOMAIN_ID` (`1`).
    pub fn hw_domain_id(&self, domain_id: IommuDomainId) -> Result<u16, DmaError> {
        if domain_id.0 == 0 {
            return Err(DmaError::InvalidParams);
        }
        let hw_did = domain_id
            .0
            .checked_add(VTD_TRANSLATED_DID_OFFSET as u32)
            .ok_or(DmaError::InvalidParams)?;
        if hw_did >= self.max_domains() || hw_did > u16::MAX as u32 {
            return Err(DmaError::OutOfMemory);
        }
        Ok(hw_did as u16)
    }

    /// Pauses or resumes background timer-tick harvesting of hardware DMAR faults
    /// (used by synchronous qualification tests so they do not race with timer tick).
    #[inline]
    pub fn set_manual_fault_capture(&self, active: bool) {
        self.manual_fault_capture.store(active, Ordering::Release);
    }

    #[inline]
    pub fn is_manual_fault_capture(&self) -> bool {
        self.manual_fault_capture.load(Ordering::Acquire)
    }

    /// Returns `true` when at least one hardware DRHD unit has `GSTS.TES == 1` active.
    pub fn translation_enabled(&self) -> bool {
        if !self.is_initialized() {
            return false;
        }
        let count = self.unit_count().min(MAX_DRHD);
        for i in 0..count {
            let u = &self.units[i];
            if u.initialized.load(Ordering::Acquire) && u.enabled.load(Ordering::Acquire) {
                // SAFETY: unit is mapped and initialized.
                let gsts = unsafe { u.read32(vtd_regs::GSTS) };
                if (gsts & (1 << 31)) != 0 {
                    return true;
                }
            }
        }
        false
    }

    /// Clears all pending hardware DMAR fault records across all active DRHDs.
    pub fn clear_all_hardware_faults(&self) {
        if !self.is_initialized() {
            return;
        }
        let count = self.unit_count().min(MAX_DRHD);
        for i in 0..count {
            let unit = &self.units[i];
            if unit.initialized.load(Ordering::Acquire) {
                // SAFETY: DRHD MMIO mapped and initialized.
                unsafe {
                    unit.clear_fault_status();
                }
            }
        }
    }

    /// Polls all active DRHD units for a real hardware DMAR fault in `FSTS` / `FRCD_REG`.
    pub fn poll_hardware_dmar_fault(&self) -> Option<VtdHardwareFault> {
        if !self.is_initialized() {
            return None;
        }
        let count = self.unit_count().min(MAX_DRHD);
        for i in 0..count {
            let unit = &self.units[i];
            if unit.initialized.load(Ordering::Acquire) {
                // SAFETY: DRHD MMIO mapped and initialized.
                if let Some(fault) = unsafe { unit.poll_fault_record(i as u8) } {
                    return Some(fault);
                }
            }
        }
        None
    }

    /// Invalidates Context Cache and IOTLB globally across every active DRHD unit (FIX-19).
    ///
    /// # Safety
    /// CPL 0, VT-d initialized.
    pub unsafe fn invalidate_context_and_iotlb_global(&self) {
        if !self.initialized.load(Ordering::Acquire) {
            return;
        }
        let count = self.count.load(Ordering::Relaxed).min(MAX_DRHD as u32) as usize;
        for i in 0..count {
            let unit = &self.units[i];
            if !unit.initialized.load(Ordering::Acquire) {
                continue;
            }
            unit.invalidate_context_global();
            unit.invalidate_iotlb_global();
        }
    }

    /// Invalidates device-selective context cache and domain IOTLB across active DRHDs
    /// governing `(bus, devfn)` (falls back to all DRHDs if no scope matches).
    ///
    /// # Safety
    /// CPL 0, VT-d initialized.
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    unsafe fn invalidate_device_and_domain(&self, hw_did: u16, bus: u8, devfn: u8) {
        if !self.initialized.load(Ordering::Acquire) {
            return;
        }
        let dev = (devfn >> 3) & 0x1F;
        let func = devfn & 0x07;
        let count = self.count.load(Ordering::Relaxed).min(MAX_DRHD as u32) as usize;
        let mut invalidated_any = false;
        for i in 0..count {
            let unit = &self.units[i];
            if !unit.initialized.load(Ordering::Acquire) {
                continue;
            }
            if unit.covers_bdf(0, bus, dev, func) {
                unit.flush_write_buffers();
                unit.invalidate_context(hw_did, bus, devfn);
                unit.invalidate_iotlb_domain(hw_did);
                invalidated_any = true;
            }
        }
        if !invalidated_any {
            for i in 0..count {
                let unit = &self.units[i];
                if !unit.initialized.load(Ordering::Acquire) {
                    continue;
                }
                unit.flush_write_buffers();
                unit.invalidate_context(hw_did, bus, devfn);
                unit.invalidate_iotlb_domain(hw_did);
            }
        }
    }

    /// Attaches PCI device `(bus, dev, func)` on ANY PCI bus (`0..=255`) to a strict translated
    /// VT-d SLPT domain (`TT_TRANSLATED`), performing the Intel VT-d Spec §6.5.3.1 safe two-step
    /// transition (Present -> Clear -> Invalidate -> New Translated -> Flush -> Invalidate).
    ///
    /// # Safety
    /// CPL 0; `slpt_root` must be a valid, 4 KiB-aligned SLPT root frame matching `self.slpt_levels()`.
    pub unsafe fn attach_device_translated(
        &self,
        bus: u8,
        dev: u8,
        func: u8,
        domain_id: IommuDomainId,
        slpt_root: PhysAddr,
    ) -> Result<u16, DmaError> {
        if dev >= 32
            || func >= 8
            || slpt_root.as_u64() == 0
            || (slpt_root.as_u64() & (PAGE_SIZE as u64 - 1)) != 0
        {
            return Err(DmaError::InvalidParams);
        }
        let hw_did = self.hw_domain_id(domain_id)?;
        if hw_did == VTD_PASSTHROUGH_DOMAIN_ID {
            return Err(DmaError::InvalidParams);
        }

        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        {
            let devfn = (dev << 3) | (func & 0x7);
            let aw = self.preferred_aw();
            let _guard = VTD_CONTEXT_LOCK.lock();

            // SAFETY: serialized by `VTD_CONTEXT_LOCK`; dynamically allocates ContextTable for bus >= 4.
            let (ctx_ptr, newly_linked) =
                unsafe { ensure_context_table_for_bus(bus) }.ok_or(DmaError::OutOfMemory)?;
            // SAFETY: `ctx_ptr` points to a valid 4 KiB `ContextTable` for `bus`, serialized by lock.
            let slot = unsafe { &mut (*ctx_ptr).entries[devfn as usize] };
            let entry_ptr = slot as *const ContextEntry as *const u8;
            let entry_len = core::mem::size_of::<ContextEntry>();

            // Step 1: If already present, clear to Not-Present and invalidate before reprogramming.
            if slot.is_present() {
                let old_did = slot.domain_id();
                *slot = ContextEntry::EMPTY;
                compiler_fence(Ordering::SeqCst);
                vtd_clflush_if_incoherent(entry_ptr, entry_len);
                // SAFETY: CPL 0, invalidating previous context mapping before replacement.
                unsafe {
                    self.invalidate_device_and_domain(old_did, bus, devfn);
                }
            }

            // Step 2: Program strict TT_TRANSLATED entry pointing to `slpt_root`.
            slot.set_translated(slpt_root, hw_did, aw);
            compiler_fence(Ordering::SeqCst);
            vtd_clflush_if_incoherent(entry_ptr, entry_len);

            // Step 3: Flush write buffers (CAP.RWBF) and invalidate Context Cache + IOTLB
            // (mandatory under CAP.CM == 1; global context invalidation when a new RootEntry was linked).
            if newly_linked {
                self.flush_write_buffers_if_required();
                // SAFETY: CPL 0, newly populated RootEntry for bus >= 4 requires global context flush.
                unsafe {
                    self.invalidate_context_and_iotlb_global();
                }
            } else {
                // SAFETY: CPL 0, invalidating device context and domain IOTLB after update.
                unsafe {
                    self.invalidate_device_and_domain(hw_did, bus, devfn);
                }
            }
            Ok(hw_did)
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
        {
            let _ = (bus, dev, func, slpt_root);
            Ok(hw_did)
        }
    }

    /// Reads a snapshot of the hardware VT-d `ContextEntry` for `(bus, dev, func)` on any bus `0..=255`.
    pub fn context_entry_snapshot(&self, bus: u8, dev: u8, func: u8) -> Option<ContextEntry> {
        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        {
            if dev >= 32 || func >= 8 {
                return None;
            }
            let devfn = ((dev << 3) | (func & 0x7)) as usize;
            let _guard = VTD_CONTEXT_LOCK.lock();
            // SAFETY: serialized by `VTD_CONTEXT_LOCK`; returns None if bus has no ContextTable yet.
            let ctx_ptr = unsafe { lookup_context_table_for_bus(bus) }?;
            // SAFETY: `ctx_ptr` is a valid 4 KiB ContextTable; `devfn < 256`.
            Some(unsafe { (*ctx_ptr).entries[devfn] })
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
        {
            let _ = (bus, dev, func);
            None
        }
    }

    /// Returns `true` iff `(bus, dev, func)` has a hardware ContextEntry in `TT_TRANSLATED` mode.
    pub fn is_device_translated(&self, bus: u8, dev: u8, func: u8) -> bool {
        self.context_entry_snapshot(bus, dev, func)
            .map(ContextEntry::is_translated)
            .unwrap_or(false)
    }

    /// Revokes a specific PCI device `(bus, devfn)` on any bus (`0..=255`) by clearing its VT-d
    /// ContextEntry to `ContextEntry::EMPTY` (Not-Present) and performing global Context + IOTLB
    /// invalidation on all DRHD units (FIX-19).
    ///
    /// # Safety
    /// CPL 0, VT-d initialized.
    pub unsafe fn revoke_device_bdf(&self, bus: u8, devfn: u8) -> bool {
        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        {
            let _guard = VTD_CONTEXT_LOCK.lock();
            let Some(ctx_ptr) = lookup_context_table_for_bus(bus) else {
                self.invalidate_context_and_iotlb_global();
                return true;
            };
            let slot = &mut (*ctx_ptr).entries[devfn as usize];
            *slot = ContextEntry::EMPTY;
            compiler_fence(Ordering::SeqCst);
            vtd_clflush_if_incoherent(
                slot as *const ContextEntry as *const u8,
                core::mem::size_of::<ContextEntry>(),
            );
            self.flush_write_buffers_if_required();
            self.invalidate_context_and_iotlb_global();
            true
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
        {
            let _ = (bus, devfn);
            false
        }
    }

    /// Invalidates the Context Cache and IOTLB for a software `IommuDomainId` by translating
    /// it to its non-colliding hardware VT-d Domain ID.
    ///
    /// # Safety
    /// CPL 0, VT-d initialized.
    pub unsafe fn flush_iotlb_for_iommu_domain(&self, domain_id: IommuDomainId, iova: u64) {
        if let Ok(hw_did) = self.hw_domain_id(domain_id) {
            // SAFETY: forwarded with validated hardware VT-d Domain ID.
            unsafe {
                self.flush_iotlb_domain(hw_did, iova);
            }
        }
    }

    /// Invalidates the Context Cache and IOTLB for `domain_id` across all initialized DRHD units
    /// using the spec-compliant Register-Based Invalidation Interface (`CCMD` + `ECAP.IRO` `IOTLB_REG`).
    ///
    /// # Safety
    /// CPL 0, VT-d initialized.
    pub unsafe fn flush_iotlb_domain(&self, domain_id: u16, _iova: u64) {
        if !self.initialized.load(Ordering::Acquire) {
            return;
        }
        let count = self.count.load(Ordering::Relaxed).min(MAX_DRHD as u32) as usize;
        for i in 0..count {
            let unit = &self.units[i];
            if !unit.initialized.load(Ordering::Acquire) {
                continue;
            }
            unit.flush_write_buffers();

            // Domain-Selective Context-Cache Invalidation (Intel VT-d Spec §10.4.6):
            // ICC[63] = 1, CIRG[62:61] = 10b (Domain-Selective), DID[15:0] = domain_id.
            let ccmd: u64 = (1u64 << 63) | (0b10u64 << 61) | (domain_id as u64);
            unit.write64(vtd_regs::CCMD, ccmd);
            let mut timeout = 1_000_000u32;
            while timeout > 0 {
                if (unit.read64(vtd_regs::CCMD) & (1u64 << 63)) == 0 {
                    break;
                }
                core::hint::spin_loop();
                timeout -= 1;
            }

            // Spec-compliant 64-bit Domain-Selective IOTLB Invalidation at `ECAP.IRO + 8`.
            unit.invalidate_iotlb_domain(domain_id);
        }
    }
}

pub static INTEL_VTD: IntelVtd = IntelVtd::new();

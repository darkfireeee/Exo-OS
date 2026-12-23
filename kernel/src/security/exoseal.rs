//! ExoSeal — inverted boot ExoShield v1.0.
//!
//! This module aggregates the operational minimum required by the spec:
//! PKS default-deny, global CET, hardened watchdog and NIC IOMMU locking.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::exophoenix::{ssr, stage0};
use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::types::PhysAddr;
use crate::memory::dma::core::types::{IommuDomainId, IovaAddr};
use crate::memory::dma::iommu::domain::{PciBdf, SLPT_MUTATION_LOCK};
use crate::memory::dma::iommu::intel_vtd::{
    is_pci_network_device, is_rmrr_safe_for_device_slpt, vtd_clflush_if_incoherent, INTEL_VTD,
};
use crate::memory::dma::iommu::page_table::{
    iommu_map_levels, max_iova_exclusive_for_levels, BuddyIommuFrameAlloc, IommuFrameAlloc,
};
use crate::memory::dma::iommu::{DomainType, IOMMU_DOMAINS};

use super::{exocage, exoledger, exoveil, SECURITY_READY};

const NORMAL_HANDOFF_FLAG: u64 = 0;
const BOOT_PHASE0_WATCHDOG_MS: u64 = 500;
const OPERATIONAL_WATCHDOG_MS: u64 = 50;
/// Translated IOVA window for NIC `NetGrant` buffers and descriptor rings (4 GiB .. 4 GiB + 256 MiB):
/// strictly disjoint from `< 4 GiB` physical RAM & BIOS RMRRs and well inside 39-bit AGAW (`AW=1`).
pub const NIC_DMA_WHITELIST_BASE: u64 = 0x0001_0000_0000;
pub const NIC_DMA_WHITELIST_END_EXCLUSIVE: u64 = 0x0001_1000_0000;

static EXOSEAL_PHASE0_DONE: AtomicBool = AtomicBool::new(false);
static EXOSEAL_COMPLETE_DONE: AtomicBool = AtomicBool::new(false);
static NIC_POLICY_LOCKED: AtomicBool = AtomicBool::new(false);
static NIC_POLICY_REQUIRED: AtomicBool = AtomicBool::new(false);
static NIC_HW_TRANSLATED: AtomicBool = AtomicBool::new(false);
static NIC_DOMAIN_ID: AtomicU32 = AtomicU32::new(0);
static NIC_DMA_BASE: AtomicU64 = AtomicU64::new(0);
static NIC_DMA_END: AtomicU64 = AtomicU64::new(0);
static NIC_RMRR_MAPPED_PAGES: AtomicU64 = AtomicU64::new(0);
/// FIX-18: Degraded hardware bitmask audited explicitly into ExoLedger (never silent):
/// bit 0 = PKS unavailable, bit 1 = CET unavailable, bit 2 = NIC IOMMU lock missing.
static EXOSEAL_DEGRADED_FLAGS: AtomicU32 = AtomicU32::new(0);

pub const DEGRADED_NO_PKS: u32 = 1 << 0;
pub const DEGRADED_NO_CET: u32 = 1 << 1;
pub const DEGRADED_NO_NIC_IOMMU: u32 = 1 << 2;

#[inline]
pub fn degraded_flags() -> u32 {
    EXOSEAL_DEGRADED_FLAGS.load(Ordering::Acquire)
}

fn record_degraded_hardware_status() {
    let mut mask = 0u32;
    if !exoveil::pks_available() {
        mask |= DEGRADED_NO_PKS;
    }
    let (cet_ss, _) = exocage::cpuid_cet_available();
    if !exocage::is_cet_global_enabled() {
        mask |= DEGRADED_NO_CET;
        if cet_ss {
            crate::arch::x86_64::terminal::debug_write(
                "[ExoCage] CET présent mais non activé : le noyau ne le gère pas encore\n".as_bytes(),
            );
        }
    }
    if NIC_POLICY_REQUIRED.load(Ordering::Acquire) && !nic_iommu_locked() {
        mask |= DEGRADED_NO_NIC_IOMMU;
    }
    EXOSEAL_DEGRADED_FLAGS.store(mask, Ordering::Release);
    if mask != 0 {
        exoledger::exo_ledger_append(exoledger::ActionTag::Custom {
            tag: 0x4445_4752, // "DEGR"
            data: mask as u64,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum P0VerifyError {
    NicIommuUnlocked,
    CetGlobalDisabled,
    DefaultDomainRevoked,
    CapsDomainExposed,
    CredentialsDomainExposed,
    TcbHotDomainExposed,
}

fn validate_phase0_state(
    nic_required: bool,
    nic_locked: bool,
    cet_supported: bool,
    cet_enabled: bool,
    pks_supported: bool,
    default_revoked: bool,
    caps_revoked: bool,
    credentials_revoked: bool,
    tcb_hot_revoked: bool,
) -> Result<(), P0VerifyError> {
    if nic_required && !nic_locked {
        return Err(P0VerifyError::NicIommuUnlocked);
    }
    if cet_supported && !cet_enabled {
        return Err(P0VerifyError::CetGlobalDisabled);
    }
    if pks_supported && default_revoked {
        return Err(P0VerifyError::DefaultDomainRevoked);
    }
    if pks_supported && !caps_revoked {
        return Err(P0VerifyError::CapsDomainExposed);
    }
    if pks_supported && !credentials_revoked {
        return Err(P0VerifyError::CredentialsDomainExposed);
    }
    if pks_supported && !tcb_hot_revoked {
        return Err(P0VerifyError::TcbHotDomainExposed);
    }
    Ok(())
}

pub fn verify_p0_fixes() -> Result<(), P0VerifyError> {
    // Refusing every CPU whose CET the kernel cannot use yet would only exclude recent ones:
    // like a CPU without CET, they boot with `DEGRADED_NO_CET` recorded.
    let (cet_supported, _) = exocage::cet_usable();
    let result = validate_phase0_state(
        NIC_POLICY_REQUIRED.load(Ordering::Acquire),
        nic_iommu_locked(),
        cet_supported,
        exocage::is_cet_global_enabled(),
        exoveil::pks_available(),
        exoveil::is_domain_revoked(exoveil::PksDomain::Default),
        exoveil::is_domain_revoked(exoveil::PksDomain::Caps),
        exoveil::is_domain_revoked(exoveil::PksDomain::Credentials),
        exoveil::is_domain_revoked(exoveil::PksDomain::TcbHot),
    );

    if let Err(error) = result {
        let step = match error {
            P0VerifyError::NicIommuUnlocked => 0,
            P0VerifyError::CetGlobalDisabled => 1,
            P0VerifyError::DefaultDomainRevoked => 2,
            P0VerifyError::CapsDomainExposed => 3,
            P0VerifyError::CredentialsDomainExposed => 4,
            P0VerifyError::TcbHotDomainExposed => 5,
        };
        exoledger::exo_ledger_append_p0(exoledger::ActionTag::BootSealViolation { step });
        // SAFETY: validated low-level operation — see block documentation.
        unsafe {
            ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).store(1, Ordering::Release);
        }
        return Err(error);
    }

    Ok(())
}

/// Identity-maps validated ACPI `RMRR` ranges matching `(bus, dev, func)` into `slpt_root`
/// per Intel VT-d Spec §8.4, rejecting any firmware range overlapping Kernel A, SSR, or Pool R3.
fn map_rmrr_regions_for_bdf(slpt_root: PhysAddr, bus: u8, dev: u8, func: u8) -> u64 {
    let levels = INTEL_VTD.slpt_levels();
    let Some(max_iova) = max_iova_exclusive_for_levels(levels) else {
        return 0;
    };
    let snoop = INTEL_VTD.snoop_control_supported();
    let (rmrrs, count) = INTEL_VTD.matching_rmrrs_for_bdf(0, bus, dev, func);
    if count == 0 {
        return 0;
    }

    let _slpt_guard = SLPT_MUTATION_LOCK.lock();
    let mut alloc = BuddyIommuFrameAlloc;
    let mut mapped_pages = 0u64;

    for i in 0..count {
        let Some(rmrr) = rmrrs[i] else {
            continue;
        };
        if !is_rmrr_safe_for_device_slpt(&rmrr, max_iova) {
            continue;
        }
        let mut addr = rmrr.base_address;
        while addr < rmrr.end_exclusive {
            // SAFETY: `slpt_root` is a valid buddy-allocated SLPT root in the kernel physmap;
            // serialized by `SLPT_MUTATION_LOCK`.
            if unsafe {
                iommu_map_levels(
                    slpt_root,
                    levels,
                    IovaAddr::new(addr),
                    PhysAddr::new(addr),
                    true,
                    true,
                    snoop,
                    &mut alloc,
                )
            }
            .is_ok()
            {
                mapped_pages = mapped_pages.saturating_add(1);
            }
            addr = addr.saturating_add(PAGE_SIZE as u64);
        }
    }

    mapped_pages
}

/// Allocates a real 4 KiB-aligned SLPT root for `domain_id` if none is installed yet.
fn ensure_domain_slpt_root(domain_id: IommuDomainId) -> Option<PhysAddr> {
    if let Some(Some(existing)) = IOMMU_DOMAINS.with_domain(domain_id, |d| d.page_table_phys()) {
        return Some(existing);
    }

    let mut alloc = BuddyIommuFrameAlloc;
    let root_phys = alloc.alloc_table()?;
    let root_virt = crate::memory::core::address::phys_to_virt(root_phys);
    vtd_clflush_if_incoherent(root_virt.as_u64() as *const u8, PAGE_SIZE);

    let installed = IOMMU_DOMAINS.with_domain_mut(domain_id, |dom| {
        if let Some(existing) = dom.page_table_phys() {
            return existing;
        }
        // SAFETY: `root_phys` is a freshly allocated, zeroed, 4 KiB-aligned SLPT frame.
        unsafe {
            dom.set_page_table(root_phys);
        }
        root_phys
    })?;

    if installed != root_phys {
        alloc.free_table(root_phys);
    }
    Some(installed)
}

/// Attaches a PCI NIC `(bus, dev, func)` to the strict translated NIC VT-d domain,
/// ensuring its SLPT root exists, mapping any validated ACPI RMRRs for that BDF,
/// and programming hardware `ContextEntry` in `TT_TRANSLATED` mode (NEVER passthrough).
pub fn ensure_nic_translated_domain_for_bdf(bus: u8, dev: u8, func: u8) -> Option<IommuDomainId> {
    if IOMMU_DOMAINS.domain_count() == 0 {
        IOMMU_DOMAINS.init();
    }

    let existing_id = NIC_DOMAIN_ID.load(Ordering::Acquire);
    let domain_id = if existing_id != 0 {
        IommuDomainId(existing_id)
    } else {
        let created = IOMMU_DOMAINS
            .create_domain(
                DomainType::Translated,
                NIC_DMA_WHITELIST_BASE,
                NIC_DMA_WHITELIST_END_EXCLUSIVE,
            )
            .ok()?;
        match NIC_DOMAIN_ID.compare_exchange(0, created.0, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                NIC_DMA_BASE.store(NIC_DMA_WHITELIST_BASE, Ordering::Release);
                NIC_DMA_END.store(NIC_DMA_WHITELIST_END_EXCLUSIVE, Ordering::Release);
                created
            }
            Err(winner) => {
                let _ = IOMMU_DOMAINS.destroy_domain(created);
                IommuDomainId(winner)
            }
        }
    };

    let slpt_root = ensure_domain_slpt_root(domain_id);
    let _ = IOMMU_DOMAINS.with_domain_mut(domain_id, |domain| {
        let _ = domain.attach_device(PciBdf::new(bus, dev, func));
        domain.activate();
    });

    if let Some(root_phys) = slpt_root {
        let rmrr_pages = map_rmrr_regions_for_bdf(root_phys, bus, dev, func);
        if rmrr_pages > 0 {
            NIC_RMRR_MAPPED_PAGES.fetch_add(rmrr_pages, Ordering::Relaxed);
        }

        if INTEL_VTD.is_initialized() && INTEL_VTD.unit_count() > 0 {
            let expected_hw_did = INTEL_VTD.hw_domain_id(domain_id).unwrap_or(0);
            let already_attached = INTEL_VTD
                .context_entry_snapshot(bus, dev, func)
                .map(|ctx| {
                    ctx.is_translated()
                        && ctx.slpt_phys() == root_phys
                        && ctx.domain_id() == expected_hw_did
                })
                .unwrap_or(false);
            if already_attached {
                NIC_HW_TRANSLATED.store(true, Ordering::Release);
            } else {
                // SAFETY: CPL 0; `root_phys` is a valid SLPT root with matching depth and RMRR mappings.
                let attached = unsafe {
                    INTEL_VTD.attach_device_translated(bus, dev, func, domain_id, root_phys)
                };
                if attached.is_ok() {
                    NIC_HW_TRANSLATED.store(true, Ordering::Release);
                } else if INTEL_VTD.translation_enabled() {
                    return None;
                }
            }
        }
    } else if INTEL_VTD.translation_enabled() {
        return None;
    }

    NIC_POLICY_REQUIRED.store(true, Ordering::Release);
    NIC_POLICY_LOCKED.store(true, Ordering::Release);
    Some(domain_id)
}

pub fn configure_nic_iommu_policy() {
    let hw_vtd_ready = INTEL_VTD.is_initialized() && INTEL_VTD.unit_count() > 0;
    if NIC_POLICY_LOCKED.load(Ordering::Acquire)
        && (!hw_vtd_ready || NIC_HW_TRANSLATED.load(Ordering::Acquire))
    {
        return;
    }

    if IOMMU_DOMAINS.domain_count() == 0 {
        IOMMU_DOMAINS.init();
    }

    let mut nic_count = 0usize;
    let mut all_attached = true;
    let mut attached_domain: Option<IommuDomainId> = None;

    for index in 0..stage0::b_device_count() {
        let Some(device) = stage0::b_device(index) else {
            continue;
        };
        if !is_pci_network_device(device.vendor_id, device.device_id, device.class_code) {
            continue;
        }
        nic_count += 1;
        match ensure_nic_translated_domain_for_bdf(device.bus, device.device, device.function) {
            Some(dom) => attached_domain = Some(dom),
            None => all_attached = false,
        }
    }

    NIC_POLICY_REQUIRED.store(nic_count > 0, Ordering::Release);

    if nic_count == 0 {
        return;
    }

    if !all_attached {
        NIC_POLICY_LOCKED.store(false, Ordering::Release);
        return;
    }

    if let Some(domain_id) = attached_domain {
        NIC_DOMAIN_ID.store(domain_id.0, Ordering::Release);
        NIC_POLICY_LOCKED.store(true, Ordering::Release);
        exoledger::exo_ledger_append_p0(exoledger::ActionTag::NicIommuLocked);

        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        {
            use core::fmt::Write;
            struct Buf {
                data: [u8; 192],
                len: usize,
            }
            impl Write for Buf {
                fn write_str(&mut self, s: &str) -> core::fmt::Result {
                    let avail = self.data.len().saturating_sub(self.len);
                    let n = s.len().min(avail);
                    self.data[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
                    self.len += n;
                    Ok(())
                }
            }
            let slpt_phys = IOMMU_DOMAINS
                .with_domain(domain_id, |d| d.page_table_phys().map(|p| p.as_u64()).unwrap_or(0))
                .unwrap_or(0);
            let hw_did = INTEL_VTD.hw_domain_id(domain_id).unwrap_or(0);
            let mut b = Buf {
                data: [0u8; 192],
                len: 0,
            };
            let _ = writeln!(
                b,
                "[ExoPhoenix] [VT-d] NIC_STRICT_TRANSLATED domain={} hw_did={} slpt={:#x} levels={} nics={} hw_attached={} rmrr_pages={}",
                domain_id.0,
                hw_did,
                slpt_phys,
                INTEL_VTD.slpt_levels(),
                nic_count,
                u8::from(nic_hardware_translated()),
                nic_rmrr_mapped_pages(),
            );
            crate::arch::x86_64::terminal::debug_write(&b.data[..b.len]);
        }
    }
}

// SAFETY: validated low-level operation — see block documentation.
pub unsafe fn exoseal_boot_phase0() {
    if EXOSEAL_PHASE0_DONE.swap(true, Ordering::AcqRel) {
        return;
    }

    configure_nic_iommu_policy();
    // SAFETY: ExoSeal phase 0 runs at boot in Ring 0, prior to normal use
    // of PKS domains.
    unsafe {
        exoveil::exoveil_init();
    }
    // SAFETY: global CET enablement is a Ring 0 prerequisite for ExoShield boot.
    let _ = unsafe { exocage::exocage_global_enable() };
    let _ = stage0::arm_apic_watchdog(BOOT_PHASE0_WATCHDOG_MS);
    record_degraded_hardware_status();
    if let Err(err) = verify_p0_fixes() {
        SECURITY_READY.store(false, Ordering::Release);
        #[cfg(all(target_os = "none", feature = "strict_exec_signatures"))]
        panic!("EXOSEAL PHASE0 VIOLATION (fail-closed): {:?}", err);
        #[cfg(not(all(target_os = "none", feature = "strict_exec_signatures")))]
        {
            let _ = err;
            return;
        }
    }
    exoledger::exo_ledger_append(exoledger::ActionTag::BootEvent { step: 0 });
}

// SAFETY: validated low-level operation — see block documentation.
pub unsafe fn exoseal_boot_complete() {
    if EXOSEAL_COMPLETE_DONE.swap(true, Ordering::AcqRel) {
        return;
    }

    if let Err(err) = verify_p0_fixes() {
        SECURITY_READY.store(false, Ordering::Release);
        #[cfg(all(target_os = "none", feature = "strict_exec_signatures"))]
        panic!("EXOSEAL COMPLETE VIOLATION (fail-closed): {:?}", err);
        #[cfg(not(all(target_os = "none", feature = "strict_exec_signatures")))]
        {
            let _ = err;
            return;
        }
    }

    // SAFETY: PKS restoration occurs at the end of security boot, in Ring 0.
    unsafe {
        exoveil::pks_restore_for_normal_ops();
    }

    // SAFETY: `SSR_HANDOFF_FLAG` points to a shared 64-bit SSR cell, mapped in
    // Ring 0 for ExoPhoenix and used here solely to return to normal mode.
    unsafe {
        ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).store(NORMAL_HANDOFF_FLAG, Ordering::Release);
    }
    SECURITY_READY.store(true, Ordering::Release);
    let _ = stage0::arm_apic_watchdog(OPERATIONAL_WATCHDOG_MS);
    exoledger::exo_ledger_append(exoledger::ActionTag::BootEvent { step: 18 });
}

#[inline]
pub fn nic_iommu_locked() -> bool {
    NIC_POLICY_LOCKED.load(Ordering::Acquire)
}

#[inline]
pub fn nic_hardware_translated() -> bool {
    NIC_HW_TRANSLATED.load(Ordering::Acquire)
}

#[inline]
pub fn nic_rmrr_mapped_pages() -> u64 {
    NIC_RMRR_MAPPED_PAGES.load(Ordering::Acquire)
}

#[inline]
pub fn nic_domain_id() -> u32 {
    NIC_DOMAIN_ID.load(Ordering::Acquire)
}

#[inline]
pub fn active_nic_domain_id() -> Option<IommuDomainId> {
    let id = NIC_DOMAIN_ID.load(Ordering::Acquire);
    (id != 0).then_some(IommuDomainId(id))
}

#[inline]
pub fn nic_dma_window() -> (u64, u64) {
    (
        NIC_DMA_BASE.load(Ordering::Acquire),
        NIC_DMA_END.load(Ordering::Acquire),
    )
}

#[cfg(test)]
mod tests {
    use super::{validate_phase0_state, P0VerifyError};

    #[test]
    fn test_validate_phase0_state_accepts_hardened_state() {
        assert_eq!(
            validate_phase0_state(true, true, true, true, true, false, true, true, true),
            Ok(())
        );
    }

    #[test]
    fn test_validate_phase0_state_accepts_absent_nic() {
        assert_eq!(
            validate_phase0_state(false, false, true, true, true, false, true, true, true),
            Ok(())
        );
    }

    #[test]
    fn test_validate_phase0_state_detects_missing_nic_lock() {
        assert_eq!(
            validate_phase0_state(true, false, true, true, true, false, true, true, true),
            Err(P0VerifyError::NicIommuUnlocked)
        );
    }

    #[test]
    fn test_validate_phase0_state_detects_exposed_caps_domain() {
        assert_eq!(
            validate_phase0_state(true, true, true, true, true, false, false, true, true),
            Err(P0VerifyError::CapsDomainExposed)
        );
    }
}

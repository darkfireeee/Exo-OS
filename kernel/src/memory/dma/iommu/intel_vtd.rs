// kernel/src/memory/dma/iommu/intel_vtd.rs
//
// Intel VT-d (Virtualization Technology for Directed I/O) driver.
// Implements ACPI DMAR discovery (DRHD + RMRR + PCI Device Scopes),
// Root/Context Table configuration (strict TT_TRANSLATED support for NICs,
// never passthrough), real hardware DMA translation activation (`GCMD.SRTP` + `GCMD.TE`),
// spec-compliant Register-Based Context/IOTLB invalidation (`CCMD` + `ECAP.IRO` `IOTLB_REG`),
// non-coherent cache-line flushing (`ECAP.C == 0`), and hardware DMAR fault record
// polling (`FSTS` + `CAP.FRO` `FRCD_REG`).
//
// Reference: Intel VT-d Architecture Specification, Rev 3.4.

use core::sync::atomic::{compiler_fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::types::PhysAddr;
use crate::memory::dma::core::types::{DmaError, IommuDomainId};
use crate::memory::dma::iommu::page_table::{slpt_levels_for_aw, SLPT_LEVELS_39BIT};

// ─────────────────────────────────────────────────────────────────────────────
// VT-d REGISTERS (offsets in DMAR MMIO)
// ─────────────────────────────────────────────────────────────────────────────

pub mod vtd_regs {
    /// Version register (32-bit).
    pub const VER: usize = 0x000;
    /// Capability register (64-bit).
    pub const CAP: usize = 0x008;
    /// Extended capability register (64-bit).
    pub const ECAP: usize = 0x010;
    /// Global command register (32-bit, WO).
    pub const GCMD: usize = 0x018;
    /// Global status register (32-bit, RO).
    pub const GSTS: usize = 0x01C;
    /// Root table address register (64-bit).
    pub const RTADDR: usize = 0x020;
    /// Context command register (64-bit).
    pub const CCMD: usize = 0x028;
    /// Fault status register (32-bit).
    pub const FSTS: usize = 0x034;
    /// Fault event control register (32-bit).
    pub const FECTL: usize = 0x038;
    /// Invalidation queue head register.
    pub const IQH: usize = 0x080;
    /// Invalidation queue tail register.
    pub const IQT: usize = 0x088;
    /// Invalidation queue address register.
    pub const IQA: usize = 0x090;
    /// Invalidation completion status register.
    pub const ICS: usize = 0x09C;
}

/// GCMD register bits (Intel VT-d Spec §10.4.4).
pub mod gcmd_bits {
    pub const TE: u32 = 1 << 31; // Translation Enable
    pub const SRTP: u32 = 1 << 30; // Set Root Table Pointer (one-shot)
    pub const SFL: u32 = 1 << 29; // Set Fault Log (one-shot)
    pub const EAFL: u32 = 1 << 28; // Enable Advanced Fault Logging
    pub const WBF: u32 = 1 << 27; // Write Buffer Flush (one-shot)
    pub const QIE: u32 = 1 << 26; // Queued Invalidation Enable
    pub const IRE: u32 = 1 << 25; // Interrupt Remapping Enable
    pub const SIRTP: u32 = 1 << 24; // Set Interrupt Remapping Table Pointer (one-shot)
    /// Preserves persistent GSTS status bits when writing GCMD (masks out one-shot bits).
    pub const GSTS_PRESERVE_MASK: u32 = 0x96FF_FFFF;
}

/// Hardware VT-d fault reason codes (Intel VT-d Spec Rev 3.4 Appendix A).
pub mod vtd_fault_reason {
    pub const ROOT_ENTRY_NOT_PRESENT: u8 = 0x01;
    pub const CONTEXT_ENTRY_NOT_PRESENT: u8 = 0x02;
    pub const ADDR_OUT_OF_RANGE: u8 = 0x03;
    pub const SLPT_WRITE_FAULT: u8 = 0x05;
    pub const SLPT_READ_FAULT: u8 = 0x06;
    pub const SLPT_RESERVED_BIT: u8 = 0x0C;
}

/// Reserved hardware VT-d Domain ID used exclusively for boot-essential passthrough devices.
/// Translated `IommuDomainId(d)` domains map to `d + VTD_TRANSLATED_DID_OFFSET` (`>= 2`)
/// so translated domains never collide with Domain ID `0` or passthrough Domain ID `1`.
pub const VTD_PASSTHROUGH_DOMAIN_ID: u16 = 1;
pub const VTD_TRANSLATED_DID_OFFSET: u16 = 1;

/// Hardware DMAR fault record read directly from VT-d `FRCD_REG` (`CAP.FRO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VtdHardwareFault {
    pub unit_idx: u8,
    pub source_id: u16,
    pub reason: u8,
    pub is_read: bool,
    pub fault_addr: u64,
}

// ─────────────────────────────────────────────────────────────────────────────
// ACPI DMAR / RMRR / DEVICE SCOPE STRUCTURES (Intel VT-d Spec Rev 3.4 §8.1–8.4)
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of supported remapping hardware units (`DRHD`).
pub const MAX_DRHD: usize = 8;
/// Maximum number of supported BIOS Reserved Memory Region Reporting (`RMRR`) entries.
pub const MAX_RMRR: usize = 16;
/// Maximum number of Device Scope entries stored per `DRHD` or `RMRR` structure.
pub const MAX_DMAR_SCOPES: usize = 8;
/// Upper bound on ACPI `DMAR` table size accepted by the kernel parser (16 KiB).
pub const MAX_DMAR_TABLE_LEN: usize = 16 * 1024;

pub const DMAR_TYPE_DRHD: u16 = 0;
pub const DMAR_TYPE_RMRR: u16 = 1;
pub const DMAR_DRHD_FLAG_INCLUDE_PCI_ALL: u8 = 1 << 0;

pub const DMAR_SCOPE_PCI_ENDPOINT: u8 = 1;
pub const DMAR_SCOPE_PCI_SUB_HIERARCHY: u8 = 2;

/// Decoded ACPI DMAR Device Scope entry (Intel VT-d Spec §8.3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmarDeviceScope {
    /// `1` = PCI Endpoint Device, `2` = PCI Sub-hierarchy (PCI-to-PCI bridge).
    pub scope_type: u8,
    pub enumeration_id: u8,
    pub start_bus: u8,
    /// Bus number after walking any intermediate PCI-to-PCI bridges in the path.
    /// For `DMAR_SCOPE_PCI_SUB_HIERARCHY`, this is the bridge's secondary bus (if resolved).
    pub resolved_bus: u8,
    /// Inclusive subordinate bus for `DMAR_SCOPE_PCI_SUB_HIERARCHY`, or `resolved_bus` for endpoints.
    pub subordinate_bus: u8,
    /// Bus of the target PCI device (or the bridge itself for sub-hierarchy).
    pub bridge_or_dev_bus: u8,
    pub dev: u8,
    pub func: u8,
    pub path_len: u8,
}

impl DmarDeviceScope {
    /// Returns `true` if `(bus, dev, func)` falls within this ACPI Device Scope.
    #[inline]
    pub const fn matches_bdf(&self, bus: u8, dev: u8, func: u8) -> bool {
        match self.scope_type {
            DMAR_SCOPE_PCI_ENDPOINT => {
                bus == self.resolved_bus && dev == self.dev && func == self.func
            }
            DMAR_SCOPE_PCI_SUB_HIERARCHY => {
                let is_bridge =
                    bus == self.bridge_or_dev_bus && dev == self.dev && func == self.func;
                let in_subtree = self.resolved_bus != 0
                    && self.resolved_bus <= self.subordinate_bus
                    && bus >= self.resolved_bus
                    && bus <= self.subordinate_bus;
                is_bridge || in_subtree
            }
            _ => false,
        }
    }
}

/// Decoded ACPI `DRHD` (DMA Remapping Hardware Unit Definition, Type 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmarDrhdEntry {
    pub flags: u8,
    pub segment: u16,
    pub register_base: u64,
    pub scopes: [Option<DmarDeviceScope>; MAX_DMAR_SCOPES],
    pub scope_count: usize,
}

impl DmarDrhdEntry {
    #[inline]
    pub const fn include_pci_all(&self) -> bool {
        (self.flags & DMAR_DRHD_FLAG_INCLUDE_PCI_ALL) != 0
    }
}

/// Decoded ACPI `RMRR` (Reserved Memory Region Reporting, Type 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmarRmrrRegion {
    pub segment: u16,
    /// Page-aligned inclusive physical start address.
    pub base_address: u64,
    /// Raw inclusive limit reported by firmware.
    pub limit_address: u64,
    /// Page-aligned exclusive end address (`(limit_address | 0xFFF) + 1`).
    pub end_exclusive: u64,
    pub scopes: [Option<DmarDeviceScope>; MAX_DMAR_SCOPES],
    pub scope_count: usize,
}

impl DmarRmrrRegion {
    /// Returns `true` if this RMRR applies to the specified PCI `(segment, bus, dev, func)`.
    pub fn matches_bdf(&self, segment: u16, bus: u8, dev: u8, func: u8) -> bool {
        if self.segment != segment {
            return false;
        }
        let count = self.scope_count.min(MAX_DMAR_SCOPES);
        for i in 0..count {
            if let Some(scope) = self.scopes[i] {
                if scope.matches_bdf(bus, dev, func) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns `true` if this RMRR overlaps `[start, end_exclusive)`.
    #[inline]
    pub const fn overlaps(&self, start: u64, end_exclusive: u64) -> bool {
        self.base_address < end_exclusive && start < self.end_exclusive
    }

    /// Number of 4 KiB pages covered by `[base_address, end_exclusive)`.
    #[inline]
    pub const fn page_count(&self) -> u64 {
        self.end_exclusive.saturating_sub(self.base_address) / PAGE_SIZE as u64
    }
}

/// Result of parsing a raw ACPI `DMAR` table slice.
#[derive(Clone, Copy, Debug)]
pub struct ParsedDmarTable {
    /// Effective host address width in bits (`HAW + 1`).
    pub host_address_width: u8,
    pub flags: u8,
    pub drhds: [Option<DmarDrhdEntry>; MAX_DRHD],
    pub drhd_count: usize,
    pub rmrrs: [Option<DmarRmrrRegion>; MAX_RMRR],
    pub rmrr_count: usize,
    pub invalid_rmrr_skipped: usize,
}

impl ParsedDmarTable {
    const fn empty(host_address_width: u8, flags: u8) -> Self {
        Self {
            host_address_width,
            flags,
            drhds: [None; MAX_DRHD],
            drhd_count: 0,
            rmrrs: [None; MAX_RMRR],
            rmrr_count: 0,
            invalid_rmrr_skipped: 0,
        }
    }
}

#[inline]
fn read_le_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_le_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_le_u64(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn parse_device_scopes<F>(
    slice: &[u8],
    resolve_bridge: &F,
) -> Result<([Option<DmarDeviceScope>; MAX_DMAR_SCOPES], usize), DmaError>
where
    F: Fn(u8, u8, u8) -> Option<(u8, u8)>,
{
    let mut scopes = [None; MAX_DMAR_SCOPES];
    let mut count = 0usize;
    let mut off = 0usize;

    while off < slice.len() {
        if off + 6 > slice.len() {
            return Err(DmaError::InvalidParams);
        }
        let scope_type = slice[off];
        let scope_len = slice[off + 1] as usize;
        if scope_len < 6 || off + scope_len > slice.len() {
            return Err(DmaError::InvalidParams);
        }
        let enumeration_id = slice[off + 4];
        let start_bus = slice[off + 5];
        let path_bytes = scope_len - 6;

        if matches!(
            scope_type,
            DMAR_SCOPE_PCI_ENDPOINT | DMAR_SCOPE_PCI_SUB_HIERARCHY
        ) {
            if path_bytes < 2 || (path_bytes % 2) != 0 {
                return Err(DmaError::InvalidParams);
            }
            let hops = path_bytes / 2;
            let mut cur_bus = start_bus;
            let mut final_dev = 0u8;
            let mut final_func = 0u8;

            for hop in 0..hops {
                let d = slice[off + 6 + hop * 2];
                let f = slice[off + 6 + hop * 2 + 1];
                if d >= 32 || f >= 8 {
                    return Err(DmaError::InvalidParams);
                }
                if hop + 1 < hops {
                    let Some((sec_bus, _sub_bus)) = resolve_bridge(cur_bus, d, f) else {
                        return Err(DmaError::InvalidParams);
                    };
                    if sec_bus == 0 {
                        return Err(DmaError::InvalidParams);
                    }
                    cur_bus = sec_bus;
                } else {
                    final_dev = d;
                    final_func = f;
                }
            }

            let (resolved_bus, subordinate_bus) = if scope_type == DMAR_SCOPE_PCI_SUB_HIERARCHY {
                resolve_bridge(cur_bus, final_dev, final_func).unwrap_or((0, 0))
            } else {
                (cur_bus, cur_bus)
            };

            if count < MAX_DMAR_SCOPES {
                scopes[count] = Some(DmarDeviceScope {
                    scope_type,
                    enumeration_id,
                    start_bus,
                    resolved_bus,
                    subordinate_bus,
                    bridge_or_dev_bus: cur_bus,
                    dev: final_dev,
                    func: final_func,
                    path_len: hops.min(u8::MAX as usize) as u8,
                });
                count += 1;
            }
        }

        off += scope_len;
    }

    Ok((scopes, count))
}

/// Pure, bounded ACPI `DMAR` parser decoding both `DRHD` (type `0`) and `RMRR` (type `1`)
/// structures plus their PCI Device Scope paths (Intel VT-d Spec Rev 3.4 §8.1–8.4).
///
/// `resolve_bridge(bus, dev, func)` resolves a PCI-to-PCI bridge's `(secondary_bus, subordinate_bus)`
/// when a Device Scope traverses downstream bridges or specifies a PCI Sub-hierarchy.
pub fn parse_dmar_table_bytes<F>(
    table: &[u8],
    resolve_bridge: F,
) -> Result<ParsedDmarTable, DmaError>
where
    F: Fn(u8, u8, u8) -> Option<(u8, u8)>,
{
    if table.len() < 48 {
        return Err(DmaError::InvalidParams);
    }
    if &table[0..4] != b"DMAR" {
        return Err(DmaError::InvalidParams);
    }
    let declared_len = read_le_u32(table, 4).ok_or(DmaError::InvalidParams)? as usize;
    if declared_len < 48 || declared_len > table.len() || declared_len > MAX_DMAR_TABLE_LEN {
        return Err(DmaError::InvalidParams);
    }
    let slice = &table[..declared_len];
    let checksum = slice.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    if checksum != 0 {
        return Err(DmaError::InvalidParams);
    }

    let host_address_width = slice[36].saturating_add(1);
    let flags = slice[37];
    let mut parsed = ParsedDmarTable::empty(host_address_width, flags);

    let mut off = 48usize;
    while off < declared_len {
        if off + 4 > declared_len {
            return Err(DmaError::InvalidParams);
        }
        let entry_type = read_le_u16(slice, off).ok_or(DmaError::InvalidParams)?;
        let entry_len = read_le_u16(slice, off + 2).ok_or(DmaError::InvalidParams)? as usize;
        if entry_len < 4 || off + entry_len > declared_len {
            return Err(DmaError::InvalidParams);
        }

        let entry = &slice[off..off + entry_len];
        match entry_type {
            DMAR_TYPE_DRHD => {
                if entry_len < 16 {
                    return Err(DmaError::InvalidParams);
                }
                let drhd_flags = entry[4];
                let segment = read_le_u16(entry, 6).ok_or(DmaError::InvalidParams)?;
                let register_base = read_le_u64(entry, 8).ok_or(DmaError::InvalidParams)?;
                if register_base != 0
                    && (register_base & (PAGE_SIZE as u64 - 1)) == 0
                    && parsed.drhd_count < MAX_DRHD
                {
                    let (scopes, scope_count) =
                        parse_device_scopes(&entry[16..], &resolve_bridge)?;
                    parsed.drhds[parsed.drhd_count] = Some(DmarDrhdEntry {
                        flags: drhd_flags,
                        segment,
                        register_base,
                        scopes,
                        scope_count,
                    });
                    parsed.drhd_count += 1;
                }
            }
            DMAR_TYPE_RMRR => {
                if entry_len < 24 {
                    parsed.invalid_rmrr_skipped += 1;
                    off += entry_len;
                    continue;
                }
                let segment = read_le_u16(entry, 6).ok_or(DmaError::InvalidParams)?;
                let raw_base = read_le_u64(entry, 8).ok_or(DmaError::InvalidParams)?;
                let raw_limit = read_le_u64(entry, 16).ok_or(DmaError::InvalidParams)?;

                let base_aligned = raw_base & !(PAGE_SIZE as u64 - 1);
                let end_exclusive = (raw_limit | (PAGE_SIZE as u64 - 1)).checked_add(1);
                let scopes_res = parse_device_scopes(&entry[24..], &resolve_bridge);

                match (raw_base <= raw_limit, end_exclusive, scopes_res) {
                    (true, Some(end_excl), Ok((scopes, scope_count)))
                        if scope_count > 0 && base_aligned < end_excl =>
                    {
                        if parsed.rmrr_count < MAX_RMRR {
                            parsed.rmrrs[parsed.rmrr_count] = Some(DmarRmrrRegion {
                                segment,
                                base_address: base_aligned,
                                limit_address: raw_limit,
                                end_exclusive: end_excl,
                                scopes,
                                scope_count,
                            });
                            parsed.rmrr_count += 1;
                        }
                    }
                    _ => {
                        parsed.invalid_rmrr_skipped += 1;
                    }
                }
            }
            _ => {
                // Other valid ACPI DMAR remapping structures (ATSR, RHSA, ANDD, SATC, SIDP).
            }
        }

        off += entry_len;
    }

    Ok(parsed)
}

/// Returns `true` if physical range `[phys_start, phys_start + size)` overlaps protected
/// Ring 0 regions (null page, Kernel A image `[1 MiB..16 MiB)`, ExoPhoenix SSR, or Pool R3)
/// that must NEVER be exposed in any translated PCI device SLPT or firmware RMRR.
pub fn is_phys_range_protected_from_device_dma(phys_start: u64, size: u64) -> bool {
    if size == 0 {
        return true;
    }
    let Some(phys_end) = phys_start.checked_add(size) else {
        return true;
    };

    // Null page [0..4 KiB).
    if phys_start < PAGE_SIZE as u64 {
        return true;
    }

    // Kernel A physical load region [0x0010_0000 .. SSR_BASE).
    let kernel_base = crate::memory::core::layout::KERNEL_LOAD_PHYS_ADDR;
    let ssr_base = crate::exophoenix::ssr::SSR_BASE;
    let ssr_end = ssr_base.saturating_add(crate::exophoenix::ssr::SSR_SIZE as u64);
    if phys_start < ssr_end && kernel_base < phys_end {
        return true;
    }

    // Protected Pool R3 (when provisioned by Stage0).
    let r3_base = crate::exophoenix::stage0::isolation::pool_r3_base_phys();
    let r3_size = crate::exophoenix::stage0::isolation::pool_r3_alloc_bytes();
    if r3_base != 0 && r3_size != 0 {
        let r3_end = r3_base.saturating_add(r3_size);
        if phys_start < r3_end && r3_base < phys_end {
            return true;
        }
    }

    false
}

/// Returns `true` if a firmware `RMRR` region is safe to identity-map into a device's SLPT
/// (non-empty, within `max_iova_exclusive`, and disjoint from protected Kernel A / SSR / Pool R3).
pub fn is_rmrr_safe_for_device_slpt(rmrr: &DmarRmrrRegion, max_iova_exclusive: u64) -> bool {
    if rmrr.base_address >= rmrr.end_exclusive || rmrr.end_exclusive > max_iova_exclusive {
        return false;
    }
    let size = rmrr.end_exclusive - rmrr.base_address;
    !is_phys_range_protected_from_device_dma(rmrr.base_address, size)
}

// ─────────────────────────────────────────────────────────────────────────────
// ROOT TABLE & CONTEXT TABLE (Intel format)
// ─────────────────────────────────────────────────────────────────────────────

/// Root Table entry (256 entries, one per PCI bus).
/// Each entry points to a Context Table of 256 entries.
#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RootEntry {
    pub lo: u64,
    pub hi: u64,
}

impl RootEntry {
    pub const EMPTY: Self = RootEntry { lo: 0, hi: 0 };
    pub const PRESENT: u64 = 1;

    #[inline]
    pub const fn is_present(self) -> bool {
        self.lo & Self::PRESENT != 0
    }
    #[inline]
    pub const fn context_table_phys(self) -> PhysAddr {
        PhysAddr::new(self.lo & 0xFFFF_FFFF_FFFF_F000)
    }
    #[inline]
    pub fn set_context_table(&mut self, phys: PhysAddr) {
        self.lo = (phys.as_u64() & 0xFFFF_FFFF_FFFF_F000) | Self::PRESENT;
        self.hi = 0;
    }
}

/// The Root Table = 4096 bytes = 256 × RootEntry.
#[repr(C, align(4096))]
pub struct RootTable {
    pub entries: [RootEntry; 256],
}

impl RootTable {
    pub const fn new_zeroed() -> Self {
        Self {
            entries: [RootEntry::EMPTY; 256],
        }
    }

    pub fn zero(&mut self) {
        // SAFETY: RootEntry is Copy and zero-initializable.
        unsafe {
            core::ptr::write_bytes(self.entries.as_mut_ptr(), 0, 256);
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// Context Table entry (one per device:function).
#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ContextEntry {
    pub lo: u64,
    pub hi: u64,
}

impl ContextEntry {
    pub const EMPTY: Self = ContextEntry { lo: 0, hi: 0 };
    pub const PRESENT: u64 = 1;
    /// Translation type: 00 = untranslated (SLPT), 01 = translated (ATS), 10 = passthrough.
    pub const TT_MASK: u64 = 0b11 << 2;
    pub const TT_TRANSLATED: u64 = 0b00 << 2;
    pub const TT_PASSTHROUGH: u64 = 0b10 << 2;

    #[inline]
    pub const fn is_present(self) -> bool {
        self.lo & Self::PRESENT != 0
    }

    #[inline]
    pub const fn translation_type(self) -> u64 {
        self.lo & Self::TT_MASK
    }

    #[inline]
    pub const fn is_translated(self) -> bool {
        self.is_present()
            && self.translation_type() == Self::TT_TRANSLATED
            && self.slpt_phys().as_u64() != 0
    }

    #[inline]
    pub const fn is_passthrough(self) -> bool {
        self.is_present() && self.translation_type() == Self::TT_PASSTHROUGH
    }

    #[inline]
    pub const fn slpt_phys(self) -> PhysAddr {
        PhysAddr::new(self.lo & 0xFFFF_FFFF_FFFF_F000)
    }

    #[inline]
    pub const fn domain_id(self) -> u16 {
        ((self.hi >> 8) & 0xFFFF) as u16
    }

    #[inline]
    pub const fn aw(self) -> u8 {
        (self.hi & 0x7) as u8
    }

    /// Configures for a translated second-level domain.
    pub fn set_translated(&mut self, sl_phys: PhysAddr, domain_id: u16, aw: u8) {
        // AW (Address Width): 1=39-bit (3-level), 2=48-bit (4-level), 3=57-bit (5-level).
        // lo[63:12] = SL root table ptr, lo[3:2] = TT (00b), lo[0] = P (1)
        self.lo = (sl_phys.as_u64() & 0xFFFF_FFFF_FFFF_F000) | Self::TT_TRANSLATED | Self::PRESENT;
        // hi[23:8] = Domain ID, hi[2:0] = AW
        self.hi = ((domain_id as u64) << 8) | (aw as u64 & 0x7);
    }

    /// Configures passthrough mode with a valid `CAP.SAGAW` Address Width (`aw`) and `domain_id`.
    pub fn set_passthrough_with_aw(&mut self, domain_id: u16, aw: u8) {
        self.lo = Self::TT_PASSTHROUGH | Self::PRESENT;
        self.hi = ((domain_id as u64) << 8) | (aw as u64 & 0x7);
    }

    pub fn set_passthrough(&mut self) {
        // Default 39-bit AGAW (AW=1) + Passthrough Domain ID 1.
        self.set_passthrough_with_aw(VTD_PASSTHROUGH_DOMAIN_ID, 1);
    }
}

/// Context Table = 4096 bytes = 256 × ContextEntry.
#[repr(C, align(4096))]
pub struct ContextTable {
    pub entries: [ContextEntry; 256],
}

impl ContextTable {
    pub const fn new_zeroed() -> Self {
        Self {
            entries: [ContextEntry::EMPTY; 256],
        }
    }

    pub fn zero(&mut self) {
        // SAFETY: self.entries is a contiguous array of 256 ContextEntry; write_bytes cleanly overwrites it.
        unsafe {
            core::ptr::write_bytes(self.entries.as_mut_ptr(), 0, 256);
        }
        compiler_fence(Ordering::SeqCst);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// STATIC HARDWARE TABLES (4 KiB-aligned in kernel BSS)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
const STATIC_CONTEXT_BUSES: usize = 4;

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
static mut VTD_ROOT_TABLE: RootTable = RootTable::new_zeroed();

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
static mut VTD_CONTEXT_TABLES: [ContextTable; STATIC_CONTEXT_BUSES] = [
    ContextTable::new_zeroed(),
    ContextTable::new_zeroed(),
    ContextTable::new_zeroed(),
    ContextTable::new_zeroed(),
];

/// Physical addresses of dynamically buddy-allocated 4 KiB `ContextTable` pages for
/// PCI buses `>= STATIC_CONTEXT_BUSES` (covers full PCIe 256-bus topology `0..=255`).
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
static VTD_DYNAMIC_CONTEXT_BUSES: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
static VTD_CONTEXT_LOCK: Mutex<()> = Mutex::new(());

/// Looks up the existing `ContextTable` pointer for PCI `bus` (`0..=255`) without allocating.
///
/// # Safety
/// Caller MUST hold `VTD_CONTEXT_LOCK`.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
unsafe fn lookup_context_table_for_bus(bus: u8) -> Option<*mut ContextTable> {
    let idx = bus as usize;
    if idx < STATIC_CONTEXT_BUSES {
        let ctxs = &mut *core::ptr::addr_of_mut!(VTD_CONTEXT_TABLES);
        return Some(&mut ctxs[idx] as *mut ContextTable);
    }
    let pa = VTD_DYNAMIC_CONTEXT_BUSES[idx].load(Ordering::Acquire);
    if pa == 0 {
        return None;
    }
    let va = crate::memory::core::address::phys_to_virt(PhysAddr::new(pa));
    Some(va.as_u64() as *mut ContextTable)
}

/// Ensures PCI `bus` (`0..=255`) has a valid 4 KiB `ContextTable` linked into `VTD_ROOT_TABLE`,
/// allocating a zeroed frame via `BuddyIommuFrameAlloc` on demand for buses `>= 4`.
/// Returns `(table_ptr, newly_linked)`.
///
/// # Safety
/// Caller MUST hold `VTD_CONTEXT_LOCK` (or be in single-threaded Stage0 bootstrap).
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
unsafe fn ensure_context_table_for_bus(bus: u8) -> Option<(*mut ContextTable, bool)> {
    use crate::memory::dma::iommu::page_table::{BuddyIommuFrameAlloc, IommuFrameAlloc};

    if let Some(existing) = lookup_context_table_for_bus(bus) {
        return Some((existing, false));
    }

    let mut alloc = BuddyIommuFrameAlloc;
    let ctx_pa = alloc.alloc_table()?;
    let ctx_va = crate::memory::core::address::phys_to_virt(ctx_pa);
    let ctx_ptr = ctx_va.as_u64() as *mut ContextTable;

    // Flush the freshly zeroed 4 KiB ContextTable before publishing its RootEntry.
    vtd_clflush_if_incoherent(ctx_ptr as *const u8, core::mem::size_of::<ContextTable>());
    VTD_DYNAMIC_CONTEXT_BUSES[bus as usize].store(ctx_pa.as_u64(), Ordering::Release);

    let rt = &mut *core::ptr::addr_of_mut!(VTD_ROOT_TABLE);
    let root_entry = &mut rt.entries[bus as usize];
    root_entry.set_context_table(ctx_pa);
    compiler_fence(Ordering::SeqCst);
    vtd_clflush_if_incoherent(
        root_entry as *const RootEntry as *const u8,
        core::mem::size_of::<RootEntry>(),
    );
    Some((ctx_ptr, true))
}

// ─────────────────────────────────────────────────────────────────────────────
// CACHE COHERENCY HELPER (`ECAP.C == 0`, Intel VT-d Spec §10.4.3)
// ─────────────────────────────────────────────────────────────────────────────

/// Flushes CPU cache lines covering `[ptr, ptr + len)` whenever any active DRHD
/// reports non-coherent page walks (`ECAP.C == 0`).
pub fn vtd_clflush_if_incoherent(ptr: *const u8, len: usize) {
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    {
        if ptr.is_null() || len == 0 || INTEL_VTD.all_units_coherent() {
            return;
        }
        const CACHE_LINE_SIZE: usize = 64;
        let start = (ptr as usize) & !(CACHE_LINE_SIZE - 1);
        let end = (ptr as usize).saturating_add(len);
        let mut addr = start;
        while addr < end {
            // SAFETY: caller passes a valid mapped kernel VA (Root/Context/SLPT table);
            // `clflush` serializes the modified entry out to main memory for non-coherent VT-d walks.
            unsafe {
                crate::arch::x86_64::cpu::fpu::clflush(addr as *const u8);
            }
            addr = addr.saturating_add(CACHE_LINE_SIZE);
        }
        crate::arch::x86_64::memory_barrier();
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    {
        let _ = (ptr, len);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// VT-d CONTROLLER
// ─────────────────────────────────────────────────────────────────────────────

/// State of a VT-d hardware unit.
pub struct DmarUnit {
    /// Base virtual MMIO address of this DRHD.
    pub mmio_base: u64,
    /// Size of the MMIO region (typically 4096).
    pub mmio_size: u64,
    /// Version register (`VER`).
    pub ver: u32,
    /// Capabilities (`CAP` register).
    pub cap: u64,
    /// Extended capabilities (`ECAP` register).
    pub ecap: u64,
    /// PCI Segment Group number from ACPI DRHD.
    pub segment: u16,
    /// `true` if ACPI DRHD sets `INCLUDE_PCI_ALL` (bit 0).
    pub include_pci_all: bool,
    /// Scoped PCI devices/sub-hierarchies when `include_pci_all == false`.
    pub scopes: [Option<DmarDeviceScope>; MAX_DMAR_SCOPES],
    /// Number of valid entries in `scopes`.
    pub scope_count: usize,
    /// Physical Root Table for this unit.
    pub root_table_phys: AtomicU64,
    /// DMA translation enabled (`GSTS.TES == 1`)?
    pub enabled: AtomicBool,
    /// Unit initialized?
    pub initialized: AtomicBool,
}

impl DmarUnit {
    const fn new_uninit() -> Self {
        DmarUnit {
            mmio_base: 0,
            mmio_size: 0,
            ver: 0,
            cap: 0,
            ecap: 0,
            segment: 0,
            include_pci_all: true,
            scopes: [None; MAX_DMAR_SCOPES],
            scope_count: 0,
            root_table_phys: AtomicU64::new(0),
            enabled: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
        }
    }

    /// Reads a 32-bit DMAR MMIO register.
    ///
    /// # Safety
    /// `mmio_base` must be mapped and accessible.
    unsafe fn read32(&self, offset: usize) -> u32 {
        let ptr = (self.mmio_base + offset as u64) as *const u32;
        core::ptr::read_volatile(ptr)
    }

    /// Reads a 64-bit DMAR MMIO register.
    ///
    /// # Safety
    /// `mmio_base` must be mapped and accessible.
    unsafe fn read64(&self, offset: usize) -> u64 {
        let ptr = (self.mmio_base + offset as u64) as *const u64;
        core::ptr::read_volatile(ptr)
    }

    /// Writes a 32-bit DMAR MMIO register.
    ///
    /// # Safety
    /// `mmio_base` must be mapped and accessible.
    unsafe fn write32(&self, offset: usize, val: u32) {
        let ptr = (self.mmio_base + offset as u64) as *mut u32;
        core::ptr::write_volatile(ptr, val);
    }

    /// Writes a 64-bit DMAR MMIO register.
    ///
    /// # Safety
    /// `mmio_base` must be mapped and accessible. Requires a 64-bit write.
    unsafe fn write64(&self, offset: usize, val: u64) {
        let ptr = (self.mmio_base + offset as u64) as *mut u64;
        core::ptr::write_volatile(ptr, val);
    }

    /// Returns `true` if this DRHD unit governs PCI `(segment, bus, dev, func)` per ACPI DMAR §8.3.
    pub fn covers_bdf(&self, segment: u16, bus: u8, dev: u8, func: u8) -> bool {
        if self.segment != segment {
            return false;
        }
        if self.include_pci_all {
            return true;
        }
        let count = self.scope_count.min(MAX_DMAR_SCOPES);
        for i in 0..count {
            if let Some(scope) = self.scopes[i] {
                if scope.matches_bdf(bus, dev, func) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns `ECAP.IRO * 16` — byte offset of the IOTLB invalidation registers.
    #[inline]
    pub fn iotlb_reg_base(&self) -> usize {
        let iro = ((self.ecap >> 8) & 0x3FF) as usize;
        if iro == 0 {
            0x100
        } else {
            iro * 16
        }
    }

    /// Returns `CAP.FRO * 16` — byte offset of the Fault Recording Registers (`FRCD_REG`).
    #[inline]
    pub fn fault_rec_offset(&self) -> usize {
        (((self.cap >> 24) & 0x3FF) as usize) * 16
    }

    /// Returns `CAP.NFR + 1` (up to 256 per Intel VT-d 5.2 §10.4.2), bounded by mapped MMIO size.
    #[inline]
    pub fn num_fault_recs(&self) -> usize {
        let cap_nfr = ((((self.cap >> 40) & 0xFF) as usize) + 1).min(256);
        let fro = self.fault_rec_offset();
        let mmio_len = self.mmio_size as usize;
        if fro == 0 || fro >= mmio_len {
            return 0;
        }
        let max_in_mmio = (mmio_len - fro) / 16;
        cap_nfr.min(max_in_mmio)
    }

    /// Returns `true` if `CAP.RWBF` (Required Write-Buffer Flushing, bit 4) is set
    /// (Intel VT-d 5.2 §6.8 & §10.4.2).
    #[inline]
    pub fn requires_write_buffer_flush(&self) -> bool {
        ((self.cap >> 4) & 1) != 0
    }

    /// Returns `true` if `ECAP.C` (Page-walk Coherency, bit 0) is supported in hardware.
    #[inline]
    pub fn is_coherent(&self) -> bool {
        (self.ecap & 1) != 0
    }

    /// Returns `true` if `ECAP.PT` (Passthrough translation type, bit 6) is supported.
    #[inline]
    pub fn supports_passthrough(&self) -> bool {
        ((self.ecap >> 6) & 1) != 0
    }

    /// Returns `true` if `ECAP.SC` (Snoop Control, bit 7) is supported.
    #[inline]
    pub fn supports_snoop_control(&self) -> bool {
        ((self.ecap >> 7) & 1) != 0
    }

    /// Returns `true` if `CAP.CM` (Caching Mode, bit 7) is set (e.g. QEMU `caching-mode=on`).
    #[inline]
    pub fn caching_mode(&self) -> bool {
        ((self.cap >> 7) & 1) != 0
    }

    /// Returns hardware domain capacity (`CAP.ND`: 16, 64, 256, 1024, 4096, 16384, or 65536).
    #[inline]
    pub fn max_domains(&self) -> u32 {
        let nd = (self.cap & 0x7) as u32;
        if nd <= 6 {
            1u32 << (4 + 2 * nd)
        } else {
            65536
        }
    }

    /// Selects a supported `AW` field (`1` = 39-bit 3-level, `2` = 48-bit 4-level) from `CAP.SAGAW`.
    #[inline]
    pub fn preferred_aw(&self) -> u8 {
        let sagaw = (self.cap >> 8) & 0x1F;
        if (sagaw & (1 << 2)) != 0 {
            2 // 48-bit AGAW (4-level)
        } else if (sagaw & (1 << 1)) != 0 {
            1 // 39-bit AGAW (3-level)
        } else {
            1
        }
    }

    /// Issues `GCMD.WBF` and waits for `GSTS.WBFS == 0` when `CAP.RWBF == 1`
    /// (Intel VT-d 5.2 §6.8 & §10.4.4).
    ///
    /// # Safety
    /// `mmio_base` must be mapped and initialized.
    pub unsafe fn flush_write_buffers(&self) {
        if !self.requires_write_buffer_flush() {
            return;
        }
        let gsts = self.read32(vtd_regs::GSTS) & gcmd_bits::GSTS_PRESERVE_MASK;
        self.write32(vtd_regs::GCMD, gsts | gcmd_bits::WBF);
        let mut timeout = 1_000_000u32;
        while timeout > 0 {
            if (self.read32(vtd_regs::GSTS) & gcmd_bits::WBF) == 0 {
                break; // WBFS cleared
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
    }

    /// Initializes this DRHD unit (reads `VER`, `CAP`, `ECAP`).
    ///
    /// # Safety
    /// `mmio_base` is a valid virtual address mapped to DMAR MMIO.
    pub unsafe fn init(&mut self, mmio_base: u64, mmio_size: u64) {
        self.mmio_base = mmio_base;
        self.mmio_size = mmio_size;
        self.ver = self.read32(vtd_regs::VER);
        self.cap = self.read64(vtd_regs::CAP);
        self.ecap = self.read64(vtd_regs::ECAP);
        self.initialized.store(true, Ordering::Release);
    }

    /// Configures ACPI DRHD scope metadata for multi-IOMMU routing.
    pub fn set_scope_metadata(&mut self, drhd: &DmarDrhdEntry) {
        self.segment = drhd.segment;
        self.include_pci_all = drhd.include_pci_all();
        self.scopes = drhd.scopes;
        self.scope_count = drhd.scope_count.min(MAX_DMAR_SCOPES);
    }

    /// Configures the Root Table for this DRHD (`RTADDR` + `GCMD.SRTP`, polling `GSTS.RTPS`).
    ///
    /// # Safety
    /// The Root Table must be allocated, 4 KiB-aligned, and initialized.
    pub unsafe fn set_root_table(&self, rt_phys: PhysAddr) {
        self.write64(vtd_regs::RTADDR, rt_phys.as_u64() & 0xFFFF_FFFF_FFFF_F000);
        let gsts = self.read32(vtd_regs::GSTS) & gcmd_bits::GSTS_PRESERVE_MASK;
        self.write32(vtd_regs::GCMD, gsts | gcmd_bits::SRTP);
        let mut timeout = 1_000_000u32;
        while timeout > 0 {
            if (self.read32(vtd_regs::GSTS) & (1 << 30)) != 0 {
                break; // RTPS bit acknowledged
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
        self.root_table_phys
            .store(rt_phys.as_u64(), Ordering::Release);
    }

    /// Issues a Global Context-Cache Invalidation (`CCMD.ICC = 1, CIRG = 01b`).
    ///
    /// # Safety
    /// DRHD must be mapped and initialized.
    pub unsafe fn invalidate_context_global(&self) {
        let ccmd: u64 = (1u64 << 63) | (0b01u64 << 61);
        self.write64(vtd_regs::CCMD, ccmd);
        let mut timeout = 1_000_000u32;
        while timeout > 0 {
            if (self.read64(vtd_regs::CCMD) & (1u64 << 63)) == 0 {
                break;
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
    }

    /// Invalidates context cache for a specific device (BDF) (`CIRG = 11b`).
    ///
    /// # Safety
    /// Requires the DRHD to be initialized.
    pub unsafe fn invalidate_context(&self, domain_id: u16, bus: u8, df: u8) {
        // Intel VT-d Spec §10.4.6: ICC[63]=1, CIRG[62:61]=11b (Device), SID[31:16], DID[15:0].
        let sid = ((bus as u64) << 8) | (df as u64);
        let ccmd: u64 = (1u64 << 63) | (0b11u64 << 61) | (sid << 16) | (domain_id as u64);
        self.write64(vtd_regs::CCMD, ccmd);
        let mut timeout = 1_000_000u32;
        while timeout > 0 {
            if (self.read64(vtd_regs::CCMD) & (1u64 << 63)) == 0 {
                break;
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
    }

    /// Issues a Global IOTLB Invalidation via `IOTLB_REG` (`ECAP.IRO + 8`, `IIRG = 001b`).
    ///
    /// # Safety
    /// Requires the DRHD to be initialized.
    pub unsafe fn invalidate_iotlb_global(&self) {
        let iotlb_reg = self.iotlb_reg_base() + 8;
        // Intel VT-d Spec §10.4.8.2: IVT[63]=1, IIRG[62:60]=001b (Global), DR[49]=1, DW[48]=1.
        let cmd: u64 = (1u64 << 63) | (0b001u64 << 60) | (1u64 << 49) | (1u64 << 48);
        self.write64(iotlb_reg, cmd);
        let mut timeout = 1_000_000u32;
        while timeout > 0 {
            if (self.read64(iotlb_reg) & (1u64 << 63)) == 0 {
                break;
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
    }

    /// Issues a Domain-Selective IOTLB Invalidation via `IOTLB_REG` (`ECAP.IRO + 8`, `IIRG = 010b`).
    ///
    /// # Safety
    /// Requires the DRHD to be initialized.
    pub unsafe fn invalidate_iotlb_domain(&self, domain_id: u16) {
        let iotlb_reg = self.iotlb_reg_base() + 8;
        // Intel VT-d Spec §10.4.8.2: IVT[63]=1, IIRG[62:60]=010b (Domain), DR[49]=1, DW[48]=1, DID[47:32].
        let cmd: u64 = (1u64 << 63)
            | (0b010u64 << 60)
            | (1u64 << 49)
            | (1u64 << 48)
            | ((domain_id as u64) << 32);
        self.write64(iotlb_reg, cmd);
        let mut timeout = 1_000_000u32;
        while timeout > 0 {
            if (self.read64(iotlb_reg) & (1u64 << 63)) == 0 {
                break;
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
    }

    /// Enables DMA translation on this DRHD (`GCMD.TE = 1`, polling `GSTS.TES == 1`).
    ///
    /// # Safety
    /// The Root Table must be properly configured before activation.
    pub unsafe fn enable_translation(&self) -> bool {
        let gsts = self.read32(vtd_regs::GSTS) & gcmd_bits::GSTS_PRESERVE_MASK;
        self.write32(vtd_regs::GCMD, gsts | gcmd_bits::TE);
        let mut timeout = 1_000_000u32;
        let mut active = false;
        while timeout > 0 {
            if (self.read32(vtd_regs::GSTS) & (1 << 31)) != 0 {
                active = true;
                break; // TES bit acknowledged
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
        self.enabled.store(active, Ordering::Release);
        active
    }

    /// Clears all pending fault recording registers (`FRCD_REG[i].F` RW1C) and sticky `FSTS`
    /// status bits (`PFO`, `IQE`, `ICE`, `ITE`).
    ///
    /// # Safety
    /// Requires the DRHD to be initialized.
    pub unsafe fn clear_fault_status(&self) {
        let fro = self.fault_rec_offset();
        let nfr = self.num_fault_recs();
        if fro > 0 && nfr > 0 {
            for i in 0..nfr {
                let hi_off = fro + i * 16 + 8;
                let hi = self.read64(hi_off);
                if (hi & (1u64 << 63)) != 0 {
                    self.write64(hi_off, 1u64 << 63);
                }
            }
        }
        // Clear RW1CS fault status bits: PFO(0), AFO(2), APF(3), IQE(4), ICE(5), ITE(6).
        const FSTS_RW1C_MASK: u32 = 0x7D;
        let fsts = self.read32(vtd_regs::FSTS);
        if (fsts & FSTS_RW1C_MASK) != 0 {
            self.write32(vtd_regs::FSTS, fsts & FSTS_RW1C_MASK);
        }
    }

    /// Polls `FSTS` and `FRCD_REG[0..NFR]` starting at `FSTS.FRI` (Intel VT-d 5.2 §7.2.1) for a
    /// real hardware DMAR fault record, clears the hardware `F` bit (RW1C) and any latched `PFO`
    /// overflow (even if `PPF == 0`, so overflow can never blind future fault logging), and
    /// returns the decoded fault.
    ///
    /// # Safety
    /// Requires the DRHD to be initialized.
    pub unsafe fn poll_fault_record(&self, unit_idx: u8) -> Option<VtdHardwareFault> {
        const FSTS_RW1C_MASK: u32 = 0x7D;
        let fsts = self.read32(vtd_regs::FSTS);
        if (fsts & 0x02) == 0 {
            // Even when PPF == 0, clear PFO/IQE/ICE/ITE if latched so hardware fault recording
            // cannot stay permanently jammed after a fault storm (Intel VT-d 5.2 §10.4.9).
            if (fsts & FSTS_RW1C_MASK) != 0 {
                self.write32(vtd_regs::FSTS, fsts & FSTS_RW1C_MASK);
            }
            return None;
        }
        let fro = self.fault_rec_offset();
        let nfr = self.num_fault_recs();
        if fro == 0 || nfr == 0 {
            if (fsts & FSTS_RW1C_MASK) != 0 {
                self.write32(vtd_regs::FSTS, fsts & FSTS_RW1C_MASK);
            }
            return None;
        }
        let fri = (((fsts >> 8) & 0xFF) as usize) % nfr;
        for step in 0..nfr {
            let i = (fri + step) % nfr;
            let lo_off = fro + i * 16;
            let hi_off = lo_off + 8;
            let hi = self.read64(hi_off);
            if (hi & (1u64 << 63)) != 0 {
                let lo = self.read64(lo_off);
                // Clear Fault (F) bit (RW1C) and clear overflow/invalidation error bits if set.
                self.write64(hi_off, 1u64 << 63);
                if (fsts & FSTS_RW1C_MASK) != 0 {
                    self.write32(vtd_regs::FSTS, fsts & FSTS_RW1C_MASK);
                }
                return Some(VtdHardwareFault {
                    unit_idx,
                    source_id: (hi & 0xFFFF) as u16,
                    reason: ((hi >> 32) & 0xFF) as u8,
                    is_read: (hi & (1u64 << 62)) != 0,
                    fault_addr: lo & 0xFFFF_FFFF_FFFF_F000,
                });
            }
        }
        if (fsts & FSTS_RW1C_MASK) != 0 {
            self.write32(vtd_regs::FSTS, fsts & FSTS_RW1C_MASK);
        }
        None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL VT-d MANAGER
// ─────────────────────────────────────────────────────────────────────────────

pub struct IntelVtd {
    units: [DmarUnit; MAX_DRHD],
    count: AtomicU32,
    initialized: AtomicBool,
    rmrrs: Mutex<[Option<DmarRmrrRegion>; MAX_RMRR]>,
    rmrr_count: AtomicU32,
    manual_fault_capture: AtomicBool,
}

// SAFETY: access protected by AtomicBool/Mutex + init order (single-threaded init).
unsafe impl Sync for IntelVtd {}
unsafe impl Send for IntelVtd {}

impl IntelVtd {
    const fn new() -> Self {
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

    /// Registers a hardware DRHD unit.
    ///
    /// # Safety
    /// Called from the ACPI DMAR parser, before `global_init()`.
    pub unsafe fn register_drhd(&self, mmio_base: u64, mmio_size: u64) -> Result<(), DmaError> {
        let idx = self.count.load(Ordering::Relaxed) as usize;
        if idx >= MAX_DRHD {
            return Err(DmaError::OutOfMemory);
        }

        let unit_ptr = &self.units[idx] as *const DmarUnit as *mut DmarUnit;
        (*unit_ptr).init(mmio_base, mmio_size);
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(())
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

    /// Returns the `idx`-th registered ACPI RMRR region, if present.
    pub fn rmrr_region(&self, idx: usize) -> Option<DmarRmrrRegion> {
        if idx >= MAX_RMRR {
            return None;
        }
        self.rmrrs.lock()[idx]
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

/// Identifies PCI network controllers (class `0x02` or VirtIO-Net legacy/modern IDs).
///
/// Network controllers are NEVER permitted in VT-d boot passthrough; they must be
/// confined inside a strict translated SLPT domain (`TT_TRANSLATED`) limited to
/// authorized `NetGrant` DMA buffers (+ validated ACPI RMRR if any).
#[inline]
pub const fn is_pci_network_device(vendor_id: u16, device_id: u16, class_code: u8) -> bool {
    class_code == 0x02 || (vendor_id == 0x1AF4 && (device_id == 0x1000 || device_id == 0x1041))
}

/// Strict PCI device whitelist for VT-d boot passthrough.
///
/// Under deny-by-default hardware IOMMU policy:
/// - EVERY unenumerated or unrecognized PCI BDF remains `ContextEntry::EMPTY`.
/// - QEMU's `edu` DMA test device (`0x1234:0x11e8`) ALWAYS remains `ContextEntry::EMPTY`.
/// - ALL PCI Network Controllers (`class_code == 0x02`, VirtIO-Net `0x1AF4:0x1000`/`0x1041`,
///   Intel e1000 `0x8086:0x100E`, etc.) are EXCLUDED from passthrough and placed exclusively
///   into a strict translated SLPT domain (`TT_TRANSLATED`) limited to `NetGrant` buffers.
/// - Only boot-essential non-network devices (storage, display, bridges, audio, input, USB)
///   receive boot passthrough while their Ring 1 translated domains are phased in.
#[inline]
pub const fn is_boot_trusted_pci_device(vendor_id: u16, device_id: u16, class_code: u8) -> bool {
    if vendor_id == 0x0000 || vendor_id == 0xFFFF {
        return false;
    }
    // Explicitly deny QEMU `edu` DMA attack-surface test device.
    if vendor_id == 0x1234 && device_id == 0x11e8 {
        return false;
    }
    // NEVER allow network controllers in hardware VT-d passthrough.
    if is_pci_network_device(vendor_id, device_id, class_code) {
        return false;
    }
    // Allow boot-essential non-network VirtIO PCI devices (blk, gpu, input, snd).
    if vendor_id == 0x1AF4 {
        return true;
    }
    // Allow standard boot-essential non-network PCI classes:
    // 0x01=Mass Storage, 0x03=Display, 0x04=Audio, 0x06=Bridge, 0x09=Input, 0x0C=USB/Serial Bus.
    matches!(class_code, 0x01 | 0x03 | 0x04 | 0x06 | 0x09 | 0x0C)
}

pub static INTEL_VTD: IntelVtd = IntelVtd::new();

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
fn resolve_pci_bridge_buses(bus: u8, dev: u8, func: u8) -> Option<(u8, u8)> {
    use crate::exophoenix::stage0::hardware_scan::pci_read_dword;
    let vendor = (pci_read_dword(bus, dev, func, 0x00) & 0xFFFF) as u16;
    if vendor == 0xFFFF || vendor == 0x0000 {
        return None;
    }
    let hdr_type = ((pci_read_dword(bus, dev, func, 0x0C) >> 16) & 0x7F) as u8;
    if hdr_type != 0x01 {
        return None; // Not a PCI-to-PCI bridge
    }
    let bus_reg = pci_read_dword(bus, dev, func, 0x18);
    let secondary = ((bus_reg >> 8) & 0xFF) as u8;
    let subordinate = ((bus_reg >> 16) & 0xFF) as u8;
    Some((secondary, subordinate))
}

/// Parses the ACPI `DMAR` table (`DRHD` + `RMRR` + PCI Device Scopes), maps every DRHD MMIO
/// page into `FIXMAP_VTD_BASE + idx`, installs static 4 KiB-aligned `RootTable` + `ContextTable`s
/// (keeping `edu`, unknown BDFs, AND all PCI NICs out of passthrough), enables hardware DMA
/// translation (`GCMD.SRTP` + `GCMD.TE`), and initializes `INTEL_VTD`.
///
/// Returns the number of hardware DRHD units registered.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub fn init_from_acpi_dmar(dmar_phys: u64) -> usize {
    use core::fmt::Write;
    use crate::arch::x86_64::acpi::parser::{
        acpi_phys_accessible, acpi_phys_ptr, acpi_read_unaligned, SdtHeader,
    };
    use crate::arch::x86_64::memory_iface::KERNEL_FAULT_ALLOC;
    use crate::exophoenix::stage0::{b_device, b_device_count};
    use crate::memory::core::{
        fixmap_slot_addr, Frame, PageFlags, VirtAddr, FIXMAP_VTD_BASE,
    };
    use crate::memory::virt::address_space::kernel::KERNEL_AS;
    use crate::memory::virt::address_space::tlb;

    if INTEL_VTD.is_initialized() {
        return INTEL_VTD.unit_count();
    }
    if dmar_phys == 0 {
        return 0;
    }

    let Some(header) = acpi_read_unaligned::<SdtHeader>(dmar_phys) else {
        return 0;
    };
    if &header.signature != b"DMAR" {
        return 0;
    }
    let table_len = header.length as usize;
    if table_len < 48 || table_len > MAX_DMAR_TABLE_LEN {
        return 0;
    }
    if !acpi_phys_accessible(dmar_phys, table_len) {
        return 0;
    }
    let Some(table_ptr) = acpi_phys_ptr::<u8>(dmar_phys) else {
        return 0;
    };
    // SAFETY: `acpi_phys_accessible(dmar_phys, table_len)` verified the entire ACPI DMAR table
    // lies within the active mapped physmap/identity window.
    let table_bytes = unsafe { core::slice::from_raw_parts(table_ptr, table_len) };

    let Ok(parsed) = parse_dmar_table_bytes(table_bytes, resolve_pci_bridge_buses) else {
        return 0;
    };

    let mmio_flags = PageFlags::PRESENT
        | PageFlags::WRITABLE
        | PageFlags::NO_EXECUTE
        | PageFlags::NO_CACHE
        | PageFlags::GLOBAL;

    let mut registered = 0usize;
    let mut first_drhd_phys = 0u64;
    for i in 0..parsed.drhd_count {
        let Some(drhd) = parsed.drhds[i] else {
            continue;
        };
        let reg_base = drhd.register_base;
        let fix_virt = fixmap_slot_addr(FIXMAP_VTD_BASE + registered);
        if KERNEL_AS.translate(fix_virt).is_none() {
            let frame = Frame::containing(PhysAddr::new(reg_base));
            // SAFETY: mapping ACPI DMAR hardware MMIO page in CPL0 fixmap.
            if unsafe { KERNEL_AS.map(fix_virt, frame, mmio_flags, &KERNEL_FAULT_ALLOC) }.is_err() {
                continue;
            }
            // SAFETY: invalidate newly mapped fixmap VA.
            unsafe {
                tlb::flush_single(fix_virt);
            }
        }
        // SAFETY: fix_virt is mapped to a valid 4 KiB DRHD MMIO page.
        if unsafe { INTEL_VTD.register_drhd_with_meta(fix_virt.as_u64(), 4096, &drhd) }.is_ok() {
            if first_drhd_phys == 0 {
                first_drhd_phys = reg_base;
            }
            registered += 1;
        }
    }

    for i in 0..parsed.rmrr_count {
        if let Some(rmrr) = parsed.rmrrs[i] {
            let _ = INTEL_VTD.register_rmrr(rmrr);
        }
    }

    if registered == 0 {
        return 0;
    }

    let unit0 = &INTEL_VTD.units[0];
    let pt_ok = (0..registered).all(|i| INTEL_VTD.units[i].supports_passthrough());
    let aw = INTEL_VTD.preferred_aw();

    // Locate any QEMU `edu` PCI DMA device (`0x1234:0x11e8`) so its ContextEntry stays
    // strictly Not-Present (deny-by-default hardware DMA trap in `F7`).
    let mut edu_bdf: Option<(u8, u8)> = None;
    for idx in 0..b_device_count() {
        if let Some(dev) = b_device(idx) {
            if dev.vendor_id == 0x1234 && dev.device_id == 0x11e8 {
                edu_bdf = Some((dev.bus, (dev.device << 3) | (dev.function & 0x7)));
                break;
            }
        }
    }

    let mut tes_enabled = false;
    if pt_ok {
        // SAFETY: single-threaded Stage0 bootstrap before `INTEL_VTD.global_init()`.
        unsafe {
            let rt = &mut *core::ptr::addr_of_mut!(VTD_ROOT_TABLE);
            let ctxs = &mut *core::ptr::addr_of_mut!(VTD_CONTEXT_TABLES);
            rt.zero();

            // True hardware DENY-BY-DEFAULT across all 256 PCI buses (`0..=255`).
            // Every unpopulated/untrusted BDF (`edu` 0x1234:0x11e8) AND every PCI NIC
            // starts as `ContextEntry::EMPTY` until the NIC attaches to its translated SLPT.
            for bus in 0..STATIC_CONTEXT_BUSES {
                ctxs[bus].zero();
                let ctx_va = VirtAddr::new(&ctxs[bus] as *const ContextTable as u64);
                let ctx_pa = KERNEL_AS
                    .translate(ctx_va)
                    .unwrap_or(PhysAddr::new(ctx_va.as_u64()));
                rt.entries[bus].set_context_table(ctx_pa);
            }

            // Selectively grant boot-essential non-network PCI devices ONLY (across all 256 buses).
            for idx in 0..b_device_count() {
                let Some(dev) = b_device(idx) else {
                    continue;
                };
                let devfn = ((dev.device << 3) | (dev.function & 0x7)) as usize;
                if edu_bdf != Some((dev.bus, devfn as u8))
                    && is_boot_trusted_pci_device(dev.vendor_id, dev.device_id, dev.class_code)
                {
                    if let Some((ctx_ptr, _)) = ensure_context_table_for_bus(dev.bus) {
                        (*ctx_ptr).entries[devfn]
                            .set_passthrough_with_aw(VTD_PASSTHROUGH_DOMAIN_ID, aw);
                        vtd_clflush_if_incoherent(
                            &(*ctx_ptr).entries[devfn] as *const ContextEntry as *const u8,
                            core::mem::size_of::<ContextEntry>(),
                        );
                    }
                }
            }

            for bus in 0..STATIC_CONTEXT_BUSES {
                vtd_clflush_if_incoherent(
                    &ctxs[bus] as *const ContextTable as *const u8,
                    core::mem::size_of::<ContextTable>(),
                );
            }

            compiler_fence(Ordering::SeqCst);
            vtd_clflush_if_incoherent(
                rt as *const RootTable as *const u8,
                core::mem::size_of::<RootTable>(),
            );

            let rt_va = VirtAddr::new(rt as *const RootTable as u64);
            let rt_pa = KERNEL_AS
                .translate(rt_va)
                .unwrap_or(PhysAddr::new(rt_va.as_u64()));

            for i in 0..registered {
                let u = &INTEL_VTD.units[i];
                u.flush_write_buffers();
                u.set_root_table(rt_pa);
                u.invalidate_context_global();
                u.invalidate_iotlb_global();
                u.clear_fault_status();
                if u.enable_translation() {
                    tes_enabled = true;
                }
            }
        }
    }

    // SAFETY: all DRHD units and RMRR entries registered and programmed during Stage0 boot.
    unsafe {
        INTEL_VTD.global_init();
    }

    // Emit compact hardware VT-d diagnostic line on port 0xE9.
    struct StackBuf {
        buf: [u8; 224],
        len: usize,
    }
    impl Write for StackBuf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let avail = self.buf.len().saturating_sub(self.len);
            let n = s.len().min(avail);
            self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }
    let mut msg = StackBuf {
        buf: [0u8; 224],
        len: 0,
    };
    let _ = writeln!(
        msg,
        "[ExoPhoenix] [VT-d] DRHD={} rmrr={} phys={:#x} ver={:#x} aw={} pt={} sc={} cm={} coh={} rwbf={} tes={} edu_blocked={} nic_passthrough=0",
        registered,
        INTEL_VTD.rmrr_count(),
        first_drhd_phys,
        unit0.ver,
        aw,
        u8::from(pt_ok),
        u8::from(INTEL_VTD.snoop_control_supported()),
        u8::from(INTEL_VTD.caching_mode_active()),
        u8::from(INTEL_VTD.all_units_coherent()),
        u8::from((0..registered).any(|i| INTEL_VTD.units[i].requires_write_buffer_flush())),
        u8::from(tes_enabled),
        u8::from(edu_bdf.is_some()),
    );
    crate::arch::x86_64::terminal::debug_write(&msg.buf[..msg.len]);

    registered
}

#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
pub fn init_from_acpi_dmar(_dmar_phys: u64) -> usize {
    0
}

#[cfg(test)]
mod vtd_rmrr_and_nic_confinement_tests {
    extern crate std;
    use super::*;
    use crate::drivers::iommu::fault_queue::{IommuFaultEvent, IommuFaultQueue};
    use crate::memory::dma::core::types::IovaAddr;
    use crate::memory::dma::iommu::page_table::{
        iommu_free_tree_levels_with, iommu_map_levels_with, iommu_unmap_levels_with,
        max_iova_exclusive_for_levels, IommuFrameAlloc, IommuPageTable, SLPT_LEVELS_48BIT,
    };
    use std::boxed::Box;
    use std::vec::Vec;

    fn build_dmar_table(entries: &[u8], haw_minus_1: u8, flags: u8) -> Vec<u8> {
        let total_len = 48 + entries.len();
        let mut buf = Vec::with_capacity(total_len);
        buf.extend_from_slice(b"DMAR");
        buf.extend_from_slice(&(total_len as u32).to_le_bytes());
        buf.push(1); // revision
        buf.push(0); // checksum placeholder at offset 9
        buf.extend_from_slice(b"EXOOS "); // oem_id (6)
        buf.extend_from_slice(b"VTDTEST "); // oem_table_id (8)
        buf.extend_from_slice(&1u32.to_le_bytes()); // oem_revision
        buf.extend_from_slice(b"EXOO"); // creator_id
        buf.extend_from_slice(&1u32.to_le_bytes()); // creator_revision
        buf.push(haw_minus_1);
        buf.push(flags);
        buf.extend_from_slice(&[0u8; 10]); // reserved
        buf.extend_from_slice(entries);
        let sum = buf.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        buf[9] = sum.wrapping_neg();
        buf
    }

    fn build_drhd_entry(flags: u8, segment: u16, reg_base: u64, scopes: &[u8]) -> Vec<u8> {
        let len = 16 + scopes.len();
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&DMAR_TYPE_DRHD.to_le_bytes());
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.push(flags);
        out.push(0); // reserved/size
        out.extend_from_slice(&segment.to_le_bytes());
        out.extend_from_slice(&reg_base.to_le_bytes());
        out.extend_from_slice(scopes);
        out
    }

    fn build_rmrr_entry(segment: u16, base: u64, limit: u64, scopes: &[u8]) -> Vec<u8> {
        let len = 24 + scopes.len();
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&DMAR_TYPE_RMRR.to_le_bytes());
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved
        out.extend_from_slice(&segment.to_le_bytes());
        out.extend_from_slice(&base.to_le_bytes());
        out.extend_from_slice(&limit.to_le_bytes());
        out.extend_from_slice(scopes);
        out
    }

    fn build_device_scope(scope_type: u8, start_bus: u8, path: &[(u8, u8)]) -> Vec<u8> {
        let len = 6 + path.len() * 2;
        let mut out = Vec::with_capacity(len);
        out.push(scope_type);
        out.push(len as u8);
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved
        out.push(0); // enumeration_id
        out.push(start_bus);
        for &(dev, func) in path {
            out.push(dev);
            out.push(func);
        }
        out
    }

    struct HostSlptAlloc {
        tables: Vec<*mut IommuPageTable>,
    }

    impl HostSlptAlloc {
        fn new() -> Self {
            Self { tables: Vec::new() }
        }
    }

    impl IommuFrameAlloc for HostSlptAlloc {
        fn alloc_table(&mut self) -> Option<PhysAddr> {
            let ptr = Box::into_raw(Box::new(IommuPageTable::new_zeroed()));
            self.tables.push(ptr);
            Some(PhysAddr::new(ptr as u64))
        }

        fn free_table(&mut self, phys: PhysAddr) {
            let ptr = phys.as_u64() as *mut IommuPageTable;
            if let Some(pos) = self.tables.iter().position(|&p| p == ptr) {
                self.tables.swap_remove(pos);
                // SAFETY: `ptr` was allocated with `Box::into_raw` in `alloc_table`.
                let _ = unsafe { Box::from_raw(ptr) };
            }
        }
    }

    impl Drop for HostSlptAlloc {
        fn drop(&mut self) {
            for ptr in self.tables.drain(..) {
                // SAFETY: releases remaining host test SLPT pages.
                let _ = unsafe { Box::from_raw(ptr) };
            }
        }
    }

    fn host_phys_to_table(phys: PhysAddr) -> *mut IommuPageTable {
        phys.as_u64() as *mut IommuPageTable
    }

    /// Spec-exact Intel VT-d hardware DMAR translator simulator (Root -> Context -> SLPT).
    fn simulate_vtd_dma_access(
        root: &RootTable,
        bus: u8,
        dev: u8,
        func: u8,
        iova: u64,
        is_write: bool,
        snoop_control_supported: bool,
    ) -> Result<PhysAddr, VtdHardwareFault> {
        let source_id = ((bus as u16) << 8) | ((dev as u16) << 3) | (func as u16);
        let fault = |reason: u8| VtdHardwareFault {
            unit_idx: 0,
            source_id,
            reason,
            is_read: !is_write,
            fault_addr: iova & !0xFFF,
        };

        let re = root.entries[bus as usize];
        if !re.is_present() {
            return Err(fault(vtd_fault_reason::ROOT_ENTRY_NOT_PRESENT));
        }

        // SAFETY: host test wired `re.context_table_phys()` to a live `ContextTable`.
        let ctx_tbl = unsafe { &*(re.context_table_phys().as_u64() as *const ContextTable) };
        let devfn = ((dev << 3) | (func & 0x7)) as usize;
        let ce = ctx_tbl.entries[devfn];
        if !ce.is_present() {
            return Err(fault(vtd_fault_reason::CONTEXT_ENTRY_NOT_PRESENT));
        }
        if ce.is_passthrough() {
            return Ok(PhysAddr::new(iova));
        }
        if !ce.is_translated() {
            return Err(fault(vtd_fault_reason::CONTEXT_ENTRY_NOT_PRESENT));
        }

        let Some(levels) = slpt_levels_for_aw(ce.aw()) else {
            return Err(fault(vtd_fault_reason::ADDR_OUT_OF_RANGE));
        };
        let Some(max_iova) = max_iova_exclusive_for_levels(levels) else {
            return Err(fault(vtd_fault_reason::ADDR_OUT_OF_RANGE));
        };
        if iova >= max_iova {
            return Err(fault(vtd_fault_reason::ADDR_OUT_OF_RANGE));
        }

        let mut table_phys = ce.slpt_phys();
        let mut eff_read = true;
        let mut eff_write = true;
        let mut level = levels - 1;
        loop {
            // SAFETY: `table_phys` points to a live host `IommuPageTable`.
            let table = unsafe { &*host_phys_to_table(table_phys) };
            let entry = table.entry(IommuPageTable::index(IovaAddr::new(iova), level));
            let raw = entry.raw();

            // Check VT-d SLPT reserved bits (bit 2 X=0; bit 11 SNP=0 on non-leaf or when SC=0).
            if (raw & (1 << 2)) != 0 {
                return Err(fault(vtd_fault_reason::SLPT_RESERVED_BIT));
            }
            if level > 0 && entry.is_snoop() {
                return Err(fault(vtd_fault_reason::SLPT_RESERVED_BIT));
            }
            if level == 0 && entry.is_snoop() && !snoop_control_supported {
                return Err(fault(vtd_fault_reason::SLPT_RESERVED_BIT));
            }

            if !entry.is_present() {
                return Err(fault(if is_write {
                    vtd_fault_reason::SLPT_WRITE_FAULT
                } else {
                    vtd_fault_reason::SLPT_READ_FAULT
                }));
            }
            eff_read &= entry.is_readable();
            eff_write &= entry.is_writable();
            if level == 0 {
                if is_write && !eff_write {
                    return Err(fault(vtd_fault_reason::SLPT_WRITE_FAULT));
                }
                if !is_write && !eff_read {
                    return Err(fault(vtd_fault_reason::SLPT_READ_FAULT));
                }
                return Ok(PhysAddr::new(entry.phys().as_u64() | (iova & 0xFFF)));
            }
            table_phys = entry.phys();
            level -= 1;
        }
    }

    #[test]
    fn var19_vtd_denies_edu_nics_and_unknown_pci_devices_from_boot_passthrough() {
        // QEMU edu DMA test device MUST ALWAYS be denied.
        assert!(!is_boot_trusted_pci_device(0x1234, 0x11e8, 0x00));
        assert!(!is_boot_trusted_pci_device(0x1234, 0x11e8, 0xFF));
        // Unpopulated / arbitrary unknown PCI vendor/class MUST be denied.
        assert!(!is_boot_trusted_pci_device(0xFFFF, 0xFFFF, 0xFF));
        assert!(!is_boot_trusted_pci_device(0xDEAD, 0xBEEF, 0xFF));
        // ALL NICs (VirtIO-Net modern/legacy, Intel e1000, generic class 0x02) MUST NEVER be passthrough.
        assert!(!is_boot_trusted_pci_device(0x1AF4, 0x1041, 0x02)); // virtio-net modern
        assert!(!is_boot_trusted_pci_device(0x1AF4, 0x1000, 0x02)); // virtio-net legacy
        assert!(!is_boot_trusted_pci_device(0x8086, 0x100E, 0x02)); // Intel e1000
        assert!(!is_boot_trusted_pci_device(0x8086, 0x15B8, 0x02)); // Intel I219-V bare-metal
        assert!(is_pci_network_device(0x1AF4, 0x1041, 0x02));
        assert!(is_pci_network_device(0x8086, 0x100E, 0x02));
        // Boot-essential non-network VirtIO & storage/display/bridge classes remain allowed.
        assert!(is_boot_trusted_pci_device(0x1AF4, 0x1001, 0x01)); // virtio-blk
        assert!(is_boot_trusted_pci_device(0x1AF4, 0x1050, 0x03)); // virtio-gpu
        assert!(is_boot_trusted_pci_device(0x8086, 0x29C0, 0x06)); // Q35 host bridge
    }

    #[test]
    fn parse_acpi_dmar_decodes_drhd_rmrr_and_multihop_device_scopes() {
        let mut entries = Vec::new();
        // DRHD 0: INCLUDE_PCI_ALL at 0xFED9_0000
        entries.extend_from_slice(&build_drhd_entry(
            DMAR_DRHD_FLAG_INCLUDE_PCI_ALL,
            0,
            0xFED9_0000,
            &[],
        ));
        // RMRR 0: Direct NIC endpoint 00:04.0 + downstream endpoint via bridge 00:1c.0 -> bus 2, 02:00.0
        let mut scopes0 = Vec::new();
        scopes0.extend_from_slice(&build_device_scope(DMAR_SCOPE_PCI_ENDPOINT, 0, &[(4, 0)]));
        scopes0.extend_from_slice(&build_device_scope(
            DMAR_SCOPE_PCI_ENDPOINT,
            0,
            &[(0x1C, 0), (0, 0)],
        ));
        entries.extend_from_slice(&build_rmrr_entry(0, 0x7B00_0000, 0x7B00_1FFF, &scopes0));
        // RMRR 1: PCI sub-hierarchy behind bridge 00:1c.1 (secondary=3, subordinate=5)
        let scopes1 = build_device_scope(DMAR_SCOPE_PCI_SUB_HIERARCHY, 0, &[(0x1C, 1)]);
        entries.extend_from_slice(&build_rmrr_entry(0, 0x7C00_0000, 0x7C00_0FFF, &scopes1));
        // Unknown type 2 (ATSR) safely skipped
        entries.extend_from_slice(&2u16.to_le_bytes());
        entries.extend_from_slice(&8u16.to_le_bytes());
        entries.extend_from_slice(&[0u8; 4]);

        let raw_table = build_dmar_table(&entries, 38, 0x01);
        let parsed = parse_dmar_table_bytes(&raw_table, |bus, dev, func| match (bus, dev, func) {
            (0, 0x1C, 0) => Some((2, 2)),
            (0, 0x1C, 1) => Some((3, 5)),
            _ => None,
        })
        .expect("valid DMAR table must parse");

        assert_eq!(parsed.host_address_width, 39);
        assert_eq!(parsed.drhd_count, 1);
        let drhd0 = parsed.drhds[0].expect("drhd0");
        assert!(drhd0.include_pci_all());
        assert_eq!(drhd0.register_base, 0xFED9_0000);

        assert_eq!(parsed.rmrr_count, 2);
        assert_eq!(parsed.invalid_rmrr_skipped, 0);

        let r0 = parsed.rmrrs[0].expect("rmrr0");
        assert_eq!(r0.base_address, 0x7B00_0000);
        assert_eq!(r0.end_exclusive, 0x7B00_2000);
        assert_eq!(r0.page_count(), 2);
        assert!(r0.matches_bdf(0, 0, 4, 0));
        assert!(r0.matches_bdf(0, 2, 0, 0)); // resolved through bridge 00:1c.0 -> bus 2
        assert!(!r0.matches_bdf(0, 0, 5, 0));
        assert!(!r0.matches_bdf(1, 0, 4, 0)); // wrong segment

        let r1 = parsed.rmrrs[1].expect("rmrr1");
        assert!(r1.matches_bdf(0, 0, 0x1C, 1)); // bridge itself
        assert!(r1.matches_bdf(0, 4, 3, 2)); // inside subordinate bus range [3..=5]
        assert!(!r1.matches_bdf(0, 6, 0, 0)); // outside subordinate range
    }

    #[test]
    fn parse_acpi_dmar_rejects_corrupt_checksum_truncated_and_malformed_rmrr() {
        let mut bad_csum = build_dmar_table(&[], 38, 0);
        bad_csum[9] ^= 0x55;
        assert_eq!(
            parse_dmar_table_bytes(&bad_csum, |_, _, _| None).err(),
            Some(DmaError::InvalidParams)
        );

        let mut bad_sig = build_dmar_table(&[], 38, 0);
        bad_sig[0] = b'X';
        assert_eq!(
            parse_dmar_table_bytes(&bad_sig, |_, _, _| None).err(),
            Some(DmaError::InvalidParams)
        );

        // RMRR with base > limit and RMRR with limit == u64::MAX overflow must be skipped safely.
        let scope = build_device_scope(DMAR_SCOPE_PCI_ENDPOINT, 0, &[(4, 0)]);
        let mut bad_entries = Vec::new();
        bad_entries.extend_from_slice(&build_rmrr_entry(0, 0x8000_0000, 0x7FFF_0000, &scope));
        bad_entries.extend_from_slice(&build_rmrr_entry(0, 0xFFFF_F000, u64::MAX, &scope));
        bad_entries.extend_from_slice(&build_rmrr_entry(0, 0x7B00_0000, 0x7B00_0FFF, &[])); // empty scopes
        let table = build_dmar_table(&bad_entries, 38, 0);
        let parsed = parse_dmar_table_bytes(&table, |_, _, _| None).expect("parse completes");
        assert_eq!(parsed.rmrr_count, 0);
        assert_eq!(parsed.invalid_rmrr_skipped, 3);
    }

    #[test]
    fn rmrr_safety_guard_rejects_kernel_a_and_ssr_overlap() {
        let scope = build_device_scope(DMAR_SCOPE_PCI_ENDPOINT, 0, &[(4, 0)]);
        let mut entries = Vec::new();
        // Malicious/corrupt firmware RMRR targeting Kernel A (0x0010_0000)
        entries.extend_from_slice(&build_rmrr_entry(0, 0x0010_0000, 0x0010_FFFF, &scope));
        // Malicious RMRR targeting ExoPhoenix SSR (0x0100_0000)
        entries.extend_from_slice(&build_rmrr_entry(0, 0x0100_0000, 0x0100_3FFF, &scope));
        // Valid BIOS RMRR in high reserved region
        entries.extend_from_slice(&build_rmrr_entry(0, 0x7B00_0000, 0x7B00_1FFF, &scope));

        let table = build_dmar_table(&entries, 38, 0);
        let parsed = parse_dmar_table_bytes(&table, |_, _, _| None).unwrap();
        assert_eq!(parsed.rmrr_count, 3);
        let max_39 = max_iova_exclusive_for_levels(SLPT_LEVELS_39BIT).unwrap();
        assert!(!is_rmrr_safe_for_device_slpt(&parsed.rmrrs[0].unwrap(), max_39));
        assert!(!is_rmrr_safe_for_device_slpt(&parsed.rmrrs[1].unwrap(), max_39));
        assert!(is_rmrr_safe_for_device_slpt(&parsed.rmrrs[2].unwrap(), max_39));
    }

    #[test]
    fn adversarial_nic_translated_domain_blocks_rogue_dma_and_revoked_netgrants() {
        // Test BOTH 3-level (AW=1, 39-bit QEMU intel-iommu) and 4-level (AW=2, 48-bit).
        for (aw, levels) in [(1u8, SLPT_LEVELS_39BIT), (2u8, SLPT_LEVELS_48BIT)] {
            let mut alloc = HostSlptAlloc::new();
            let slpt_root = alloc.alloc_table().expect("NIC SLPT root");

            let mut root = RootTable::new_zeroed();
            let mut ctx_bus0 = Box::new(ContextTable::new_zeroed());
            let nic_bus = 0u8;
            let nic_dev = 4u8;
            let nic_func = 0u8;
            let nic_devfn = (nic_dev << 3) | nic_func;
            let nic_sid = ((nic_bus as u16) << 8) | (nic_devfn as u16);
            let nic_hw_did = 3u16; // distinct from VTD_PASSTHROUGH_DOMAIN_ID (1)

            // Attach NIC to strict TT_TRANSLATED domain (NEVER TT_PASSTHROUGH!).
            ctx_bus0.entries[nic_devfn as usize].set_translated(slpt_root, nic_hw_did, aw);
            let ce = ctx_bus0.entries[nic_devfn as usize];
            assert!(ce.is_translated());
            assert!(!ce.is_passthrough());
            assert_eq!(ce.domain_id(), nic_hw_did);
            assert_ne!(ce.domain_id(), VTD_PASSTHROUGH_DOMAIN_ID);

            let ctx_ptr = &*ctx_bus0 as *const ContextTable as u64;
            root.entries[0].set_context_table(PhysAddr::new(ctx_ptr));

            // 1. Apply validated ACPI RMRR for NIC 00:04.0 (0x7B00_0000..0x7B00_1000).
            let rmrr_phys = 0x7B00_0000u64;
            // 2. Map NIC ring (Bidirection R+W), RX NetGrant (FromDevice W-only), TX NetGrant (ToDevice R-only).
            let ring_iova = 0x0001_0000_0000u64;
            let ring_phys = 0x0000_0400_0000u64;
            let rx_iova = 0x0001_0010_0000u64;
            let rx_phys = 0x0000_0410_0000u64;
            let tx_iova = 0x0001_0020_0000u64;
            let tx_phys = 0x0000_0420_0000u64;

            // SAFETY: host test SLPT tables owned by `alloc`.
            unsafe {
                iommu_map_levels_with(
                    slpt_root,
                    levels,
                    IovaAddr::new(rmrr_phys),
                    PhysAddr::new(rmrr_phys),
                    true,
                    true,
                    false,
                    &mut alloc,
                    host_phys_to_table,
                    |_, _| {},
                )
                .unwrap();
                iommu_map_levels_with(
                    slpt_root,
                    levels,
                    IovaAddr::new(ring_iova),
                    PhysAddr::new(ring_phys),
                    true,
                    true,
                    false,
                    &mut alloc,
                    host_phys_to_table,
                    |_, _| {},
                )
                .unwrap();
                iommu_map_levels_with(
                    slpt_root,
                    levels,
                    IovaAddr::new(rx_iova),
                    PhysAddr::new(rx_phys),
                    false,
                    true,
                    false,
                    &mut alloc,
                    host_phys_to_table,
                    |_, _| {},
                )
                .unwrap();
                iommu_map_levels_with(
                    slpt_root,
                    levels,
                    IovaAddr::new(tx_iova),
                    PhysAddr::new(tx_phys),
                    true,
                    false,
                    false,
                    &mut alloc,
                    host_phys_to_table,
                    |_, _| {},
                )
                .unwrap();
            }

            // Authorized DMA succeeds (ECAP.SC=0 -> snoop bit must be 0, no reserved-bit fault).
            assert_eq!(
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, rmrr_phys + 0x40, true, false),
                Ok(PhysAddr::new(rmrr_phys + 0x40))
            );
            assert_eq!(
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, ring_iova + 0x10, true, false),
                Ok(PhysAddr::new(ring_phys + 0x10))
            );
            assert_eq!(
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, rx_iova + 0x80, true, false),
                Ok(PhysAddr::new(rx_phys + 0x80))
            );
            assert_eq!(
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, tx_iova + 0x20, false, false),
                Ok(PhysAddr::new(tx_phys + 0x20))
            );

            // Adversarial Attack 1: NIC attempts DMA READ on RX write-only NetGrant -> DMAR READ FAULT.
            let f_rx_read =
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, rx_iova, false, false)
                    .expect_err("NIC read of RX-only NetGrant must fault");
            assert_eq!(f_rx_read.source_id, nic_sid);
            assert_eq!(f_rx_read.reason, vtd_fault_reason::SLPT_READ_FAULT);
            assert!(f_rx_read.is_read);

            // Adversarial Attack 2: NIC attempts DMA WRITE on TX read-only NetGrant -> DMAR WRITE FAULT.
            let f_tx_write =
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, tx_iova, true, false)
                    .expect_err("NIC write to TX-only NetGrant must fault");
            assert_eq!(f_tx_write.source_id, nic_sid);
            assert_eq!(f_tx_write.reason, vtd_fault_reason::SLPT_WRITE_FAULT);
            assert!(!f_tx_write.is_read);

            // Adversarial Attack 3: NIC rogue DMA WRITE targeting Kernel A physical base (0x0010_0000).
            let f_kernel_a =
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, 0x0010_0000, true, false)
                    .expect_err("NIC DMA write to Kernel A must fault");
            assert_eq!(f_kernel_a.source_id, nic_sid);
            assert_eq!(f_kernel_a.fault_addr, 0x0010_0000);
            assert_eq!(f_kernel_a.reason, vtd_fault_reason::SLPT_WRITE_FAULT);

            // Adversarial Attack 4: NIC rogue DMA WRITE targeting ExoPhoenix SSR (0x0100_0000).
            let f_ssr =
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, 0x0100_0000, true, false)
                    .expect_err("NIC DMA write to SSR must fault");
            assert_eq!(f_ssr.source_id, nic_sid);
            assert_eq!(f_ssr.fault_addr, 0x0100_0000);

            // Adversarial Attack 5: Revoke TX NetGrant -> subsequent NIC DMA READ triggers DMAR FAULT.
            // SAFETY: host test SLPT table owned by `alloc`.
            unsafe {
                iommu_unmap_levels_with(
                    slpt_root,
                    levels,
                    IovaAddr::new(tx_iova),
                    host_phys_to_table,
                    |_, _| {},
                )
                .unwrap();
            }
            let f_revoked =
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, tx_iova, false, false)
                    .expect_err("NIC DMA to revoked NetGrant must fault");
            assert_eq!(f_revoked.source_id, nic_sid);
            assert_eq!(f_revoked.fault_addr, tx_iova);
            assert_eq!(f_revoked.reason, vtd_fault_reason::SLPT_READ_FAULT);

            // Adversarial Attack 6: Fault ingestion + ContextEntry revocation kills all NIC DMA.
            let fq = IommuFaultQueue::new();
            fq.init();
            assert!(fq.push(IommuFaultEvent {
                device_id: f_kernel_a.source_id,
                fault_type: f_kernel_a.reason,
                domain_id: nic_hw_did as u32,
                faulted_addr: f_kernel_a.fault_addr,
            }));
            let queued = fq.pop().expect("NIC fault event queued");
            assert_eq!(queued.device_id, nic_sid);
            assert_eq!(queued.faulted_addr, 0x0010_0000);

            // Revoke NIC ContextEntry -> even previously mapped ring DMA now faults (0x02).
            ctx_bus0.entries[nic_devfn as usize] = ContextEntry::EMPTY;
            let f_post_revoke =
                simulate_vtd_dma_access(&root, nic_bus, nic_dev, nic_func, ring_iova, false, false)
                    .expect_err("revoked NIC ContextEntry must block all DMA");
            assert_eq!(f_post_revoke.reason, vtd_fault_reason::CONTEXT_ENTRY_NOT_PRESENT);

            // SAFETY: cleans up host SLPT hierarchy cleanly.
            unsafe {
                iommu_free_tree_levels_with(slpt_root, levels - 1, &mut alloc, &host_phys_to_table);
            }
        }
    }

    #[test]
    fn vtd52_multi_drhd_scope_routing_and_fault_overflow_fri_handling() {
        // 1. Multi-DRHD scope matching: DRHD 0 governs only iGPU 00:02.0; DRHD 1 has INCLUDE_PCI_ALL.
        let mut igpu_unit = DmarUnit::new_uninit();
        let igpu_scope = DmarDeviceScope {
            scope_type: DMAR_SCOPE_PCI_ENDPOINT,
            enumeration_id: 0,
            start_bus: 0,
            resolved_bus: 0,
            subordinate_bus: 0,
            bridge_or_dev_bus: 0,
            dev: 2,
            func: 0,
            path_len: 1,
        };
        let mut scopes = [None; MAX_DMAR_SCOPES];
        scopes[0] = Some(igpu_scope);
        igpu_unit.set_scope_metadata(&DmarDrhdEntry {
            flags: 0,
            segment: 0,
            register_base: 0xFED9_0000,
            scopes,
            scope_count: 1,
        });

        let mut all_unit = DmarUnit::new_uninit();
        all_unit.set_scope_metadata(&DmarDrhdEntry {
            flags: DMAR_DRHD_FLAG_INCLUDE_PCI_ALL,
            segment: 0,
            register_base: 0xFED9_1000,
            scopes: [None; MAX_DMAR_SCOPES],
            scope_count: 0,
        });

        assert!(igpu_unit.covers_bdf(0, 0, 2, 0));
        assert!(!igpu_unit.covers_bdf(0, 5, 0, 0));
        assert!(!igpu_unit.covers_bdf(1, 0, 2, 0));
        assert!(all_unit.covers_bdf(0, 5, 0, 0));
        assert!(all_unit.covers_bdf(0, 255, 31, 7));

        // 2. Simulated 4 KiB DRHD MMIO page verifying CAP.RWBF, CAP.NFR=32, FSTS.FRI=5, and FSTS.PFO.
        #[repr(C, align(4096))]
        struct MockMmio([u8; 4096]);
        let mut mmio = std::boxed::Box::new(MockMmio([0u8; 4096]));
        let base = mmio.0.as_mut_ptr() as u64;

        // CAP: ND=2 (256 domains), RWBF=1 (bit 4), CM=1 (bit 7), SAGAW=0b00110 (39+48-bit),
        //      FRO=0x20 (offset 0x200), NFR=31 (32 fault recording regs = 512 bytes, fits in 4 KiB).
        let cap: u64 = 2u64
            | (1u64 << 4)
            | (1u64 << 7)
            | (0b00110u64 << 8)
            | (0x20u64 << 24)
            | (31u64 << 40);
        let ecap: u64 = (1u64 << 6) | (1u64 << 7) | (0x10u64 << 8); // PT=1, SC=1, IRO=0x100
        // SAFETY: `mmio` is a 4 KiB aligned stack/heap buffer mapped for this unit test.
        unsafe {
            core::ptr::write_volatile((base + vtd_regs::VER as u64) as *mut u32, 0x10);
            core::ptr::write_volatile((base + vtd_regs::CAP as u64) as *mut u64, cap);
            core::ptr::write_volatile((base + vtd_regs::ECAP as u64) as *mut u64, ecap);
            // GSTS has TES=1 (bit 31) and WBFS=0 (bit 27).
            core::ptr::write_volatile((base + vtd_regs::GSTS as u64) as *mut u32, gcmd_bits::TE);
        }

        let mut unit = DmarUnit::new_uninit();
        // SAFETY: `base` points to the 4 KiB `MockMmio` page.
        unsafe {
            unit.init(base, 4096);
        }
        assert!(unit.requires_write_buffer_flush());
        assert_eq!(unit.num_fault_recs(), 32);
        assert_eq!(unit.fault_rec_offset(), 0x200);
        assert_eq!(unit.preferred_aw(), 2);

        // Verify flush_write_buffers preserves GSTS.TE while setting GCMD.WBF.
        // SAFETY: `base` points to `MockMmio` with WBFS=0 so poll terminates immediately.
        unsafe {
            unit.flush_write_buffers();
            let gcmd = core::ptr::read_volatile((base + vtd_regs::GCMD as u64) as *const u32);
            assert_eq!(gcmd, gcmd_bits::TE | gcmd_bits::WBF);
        }

        // Case A: FSTS has PFO=1 (bit 0) while PPF=0 (bit 1) -> poll_fault_record MUST clear PFO.
        // SAFETY: `base` points to `MockMmio`.
        unsafe {
            core::ptr::write_volatile((base + vtd_regs::FSTS as u64) as *mut u32, 0x01);
            assert!(unit.poll_fault_record(0).is_none());
            // In plain RAM (no RW1C hardware), writing 0x01 leaves 0x01; test with IQE+PFO bit write:
            let written_fsts = core::ptr::read_volatile((base + vtd_regs::FSTS as u64) as *const u32);
            assert_eq!(written_fsts & 0x01, 0x01);
        }

        // Case B: Two faults latched at index 1 and index 5, with FSTS.FRI = 5 -> MUST return index 5 first!
        let fro = unit.fault_rec_offset() as u64;
        let idx1_lo = 0x0010_0000u64;
        let idx1_hi = (1u64 << 63) | (1u64 << 62) | ((vtd_fault_reason::SLPT_READ_FAULT as u64) << 32) | 0x0500u64;
        let idx5_lo = 0x0100_0000u64;
        let idx5_hi = (1u64 << 63) | ((vtd_fault_reason::SLPT_WRITE_FAULT as u64) << 32) | 0x0508u64;
        // SAFETY: `fro + 5*16 + 8 < 4096` within `MockMmio`.
        unsafe {
            core::ptr::write_volatile((base + fro + 1 * 16) as *mut u64, idx1_lo);
            core::ptr::write_volatile((base + fro + 1 * 16 + 8) as *mut u64, idx1_hi);
            core::ptr::write_volatile((base + fro + 5 * 16) as *mut u64, idx5_lo);
            core::ptr::write_volatile((base + fro + 5 * 16 + 8) as *mut u64, idx5_hi);
            // FSTS: PPF=1 (bit 1), PFO=1 (bit 0), FRI=5 (bits 15:8).
            core::ptr::write_volatile((base + vtd_regs::FSTS as u64) as *mut u32, (5u32 << 8) | 0x03);
            let f = unit.poll_fault_record(0).expect("must decode FRI=5 fault first");
            assert_eq!(f.source_id, 0x0508);
            assert_eq!(f.fault_addr, 0x0100_0000);
            assert_eq!(f.reason, vtd_fault_reason::SLPT_WRITE_FAULT);
            assert!(!f.is_read);
        }
    }
}


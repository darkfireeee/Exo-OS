//! The ACPI table that says which units there are, and which devices each one has.

use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::dma::core::types::DmaError;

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

    /// Number of 4 KiB pages covered by `[base_address, end_exclusive)`.
    #[cfg(test)]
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

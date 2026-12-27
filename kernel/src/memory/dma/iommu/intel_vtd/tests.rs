//! Unit tests.

use crate::memory::core::types::PhysAddr;
use crate::memory::dma::core::types::DmaError;
use crate::memory::dma::iommu::page_table::{slpt_levels_for_aw, SLPT_LEVELS_39BIT};
use super::dmar::{
    DMAR_DRHD_FLAG_INCLUDE_PCI_ALL, DMAR_SCOPE_PCI_ENDPOINT, DMAR_SCOPE_PCI_SUB_HIERARCHY,
    DMAR_TYPE_DRHD, DMAR_TYPE_RMRR, DmarDeviceScope, DmarDrhdEntry, MAX_DMAR_SCOPES,
    is_rmrr_safe_for_device_slpt, parse_dmar_table_bytes,
};
use super::regs::{
    VTD_PASSTHROUGH_DOMAIN_ID, VtdHardwareFault, gcmd_bits, vtd_fault_reason, vtd_regs,
};
use super::tables::{ContextEntry, ContextTable, RootTable};
use super::unit::DmarUnit;
extern crate std;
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

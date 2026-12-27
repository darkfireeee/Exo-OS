//! A network card that attacks memory: what it tries, and where it is stopped.

use crate::exophoenix::stage0;
use crate::memory::dma::iommu::INTEL_VTD;

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::dma::decode_pci_mem_bar;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::dma::map_fixmap_mmio_page;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::dma::poll_vtd_fault_matching;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::nic_queues::NicProbeHw;

#[derive(Clone, Copy, Default)]
pub(super) struct NicVtdAdversarialReport {
    /// Vector 1: Unmapped Kernel A (`0x0010_0000`) read blocked (`reason=0x06`, 0 bytes changed).
    pub(super) kernel_a_fault: Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault>,
    /// Vector 2: Unmapped ExoPhoenix SSR (`0x0100_0000`) read blocked (`reason=0x06`, 0 bytes changed).
    pub(super) ssr_fault: Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault>,
    /// Vector 3: Directional RX Write-Only (`FromDevice`, R=0 W=1) read violation blocked (`reason=0x06`).
    pub(super) dir_rx_read_fault: Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault>,
    /// Vector 4: Directional TX Read-Only (`ToDevice`, R=1 W=0) write violation blocked (`reason=0x05`, write=1, canary intact).
    pub(super) dir_tx_write_fault: Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault>,
    /// Vector 5: Temporal Use-After-Revoke (`Bidirection` primed IOTLB -> unmap + sync IOTLB flush -> re-kick blocked `reason=0x06`).
    pub(super) uaf_revoked_fault: Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault>,
    /// PCI bus number of the probed NIC (verifies multi-bus >= 5 dynamic ContextTables).
    pub(super) nic_bus: u8,
}

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
fn log_nic_vtd_vector(
    label: &str,
    nic_dom: u32,
    bus: u8,
    fault: &crate::memory::dma::iommu::intel_vtd::VtdHardwareFault,
) {
    use core::fmt::Write;
    struct LineBuf {
        buf: [u8; 200],
        len: usize,
    }
    impl Write for LineBuf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let avail = self.buf.len().saturating_sub(self.len);
            let n = s.len().min(avail);
            self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }
    let mut line = LineBuf {
        buf: [0u8; 200],
        len: 0,
    };
    let _ = writeln!(
        line,
        "[ExoPhoenix] [VT-d] {} unit={} bus={} sid={:#06x} domain={} addr={:#x} reason={:#04x} write={}",
        label,
        fault.unit_idx,
        bus,
        fault.source_id,
        nic_dom,
        fault.fault_addr,
        fault.reason,
        u8::from(!fault.is_read),
    );
    crate::arch::x86_64::terminal::debug_write(&line.buf[..line.len]);
}

/// Runs the 5-vector REAL hardware adversarial PCI DMA suite originating from an enumerated NIC
/// (`e1000` `0x8086:0x100E` or `virtio-net` modern `0x1AF4:0x1041`) while the NIC is strictly
/// confined in Intel VT-d `TT_TRANSLATED` mode (`NIC_DOMAIN_ID`):
/// - Vector 1: Unmapped Kernel A (`0x0010_0000`) read -> `reason=0x06`, 0 bytes modified.
/// - Vector 2: Unmapped ExoPhoenix SSR (`0x0100_0000`) read -> `reason=0x06`, 0 bytes modified.
/// - Vector 3: Directional RX Write-Only (`FromDevice`, `R=0 W=1`) read violation -> `reason=0x06`.
/// - Vector 4: Directional TX Read-Only (`ToDevice`, `R=1 W=0`) write violation -> `reason=0x05` (`write=1`), canary intact.
/// - Vector 5: Temporal Use-After-Revoke (Thunderclap): valid `Bidirection` TX read completes & primes IOTLB ->
///             `IOVA_ALLOCATOR.unmap()` (SLPT clear + sync IOTLB flush) -> immediate re-kick trapped `reason=0x06`.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) fn run_nic_vtd_adversarial_suite() -> NicVtdAdversarialReport {
    use crate::arch::constants::SSR_PHYS_BASE;
    use crate::exophoenix::stage0::hardware_scan::{pci_read_dword, pci_write_dword};
    use crate::memory::core::{
        phys_to_virt, AllocFlags, PhysAddr, FIXMAP_NIC_MMIO, FIXMAP_NIC_MMIO_AUX, PAGE_SIZE,
    };
    use crate::memory::dma::core::mapping::IOVA_ALLOCATOR;
    use crate::memory::dma::core::types::{DmaDirection, DmaMapFlags};
    use crate::memory::dma::iommu::page_table::{iommu_walk_levels, IommuWalkResult};
    use crate::memory::dma::iommu::IOMMU_DOMAINS;
    use crate::memory::physical::allocator::buddy;

    const TARGET_KERNEL_A_PHYS: u64 = 0x0010_0000;
    const VTD_REASON_WRITE_DENIED: u8 = 0x05;
    const VTD_REASON_READ_DENIED: u8 = 0x06;
    let mut report = NicVtdAdversarialReport::default();

    if !INTEL_VTD.translation_enabled() {
        return report;
    }

    // 1. Locate an enumerated NIC (prefer e1000 0x8086:0x100E, else VirtIO-Net modern 0x1AF4:0x1041).
    let mut e1000_dev = None;
    let mut virtio_dev = None;
    for idx in 0..stage0::b_device_count() {
        if let Some(dev) = stage0::b_device(idx) {
            if dev.vendor_id == 0x8086 && dev.device_id == 0x100E {
                e1000_dev = Some(dev);
                break;
            }
            if dev.vendor_id == 0x1AF4 && dev.device_id == 0x1041 && virtio_dev.is_none() {
                virtio_dev = Some(dev);
            }
        }
    }
    let Some(dev) = e1000_dev.or(virtio_dev) else {
        return report;
    };
    report.nic_bus = dev.bus;
    let expected_sid: u16 =
        ((dev.bus as u16) << 8) | ((dev.device as u16) << 3) | (dev.function as u16);

    // 2. Confirm hardware ContextEntry is strictly TT_TRANSLATED (NEVER passthrough).
    let Some(nic_dom) = crate::security::exoseal::ensure_nic_translated_domain_for_bdf(
        dev.bus,
        dev.device,
        dev.function,
    ) else {
        return report;
    };
    if !INTEL_VTD.is_device_translated(dev.bus, dev.device, dev.function) {
        return report;
    }
    let Some(slpt_root) = IOMMU_DOMAINS
        .with_domain(nic_dom, |d| d.page_table_phys())
        .flatten()
    else {
        return report;
    };
    let levels = INTEL_VTD.slpt_levels();

    // 3. Map NIC MMIO into CPL0 fixmap slots.
    let cmd = pci_read_dword(dev.bus, dev.device, dev.function, 0x04);
    pci_write_dword(dev.bus, dev.device, dev.function, 0x04, cmd | 0x0000_0006);

    let hw = if dev.vendor_id == 0x8086 && dev.device_id == 0x100E {
        let Some(bar0_phys) = decode_pci_mem_bar(dev.bus, dev.device, dev.function, 0) else {
            return report;
        };
        let Some(ctrl_base) = map_fixmap_mmio_page(FIXMAP_NIC_MMIO, bar0_phys) else {
            return report;
        };
        let Some(tx_base) = map_fixmap_mmio_page(FIXMAP_NIC_MMIO_AUX, bar0_phys + 0x3000) else {
            return report;
        };
        NicProbeHw::E1000 {
            bar0_phys,
            ctrl_base,
            tx_base,
        }
    } else {
        let mut common_bar: Option<(u8, u32)> = None;
        let mut notify_bar: Option<(u8, u32, u32)> = None;
        let status_reg = pci_read_dword(dev.bus, dev.device, dev.function, 0x04) >> 16;
        if (status_reg & (1 << 4)) != 0 {
            let mut cap_ptr = (pci_read_dword(dev.bus, dev.device, dev.function, 0x34) & 0xFC) as u8;
            let mut hops = 0u8;
            while cap_ptr >= 0x40 && hops < 48 {
                hops += 1;
                let dw0 = pci_read_dword(dev.bus, dev.device, dev.function, cap_ptr);
                let cap_id = (dw0 & 0xFF) as u8;
                let next = ((dw0 >> 8) & 0xFC) as u8;
                let cfg_type = ((dw0 >> 24) & 0xFF) as u8;
                if cap_id == 0x09 {
                    let dw1 = pci_read_dword(dev.bus, dev.device, dev.function, cap_ptr + 4);
                    let bar = (dw1 & 0xFF) as u8;
                    let off = pci_read_dword(dev.bus, dev.device, dev.function, cap_ptr + 8);
                    if cfg_type == 1 {
                        common_bar = Some((bar, off));
                    } else if cfg_type == 2 {
                        let mult = pci_read_dword(dev.bus, dev.device, dev.function, cap_ptr + 16);
                        notify_bar = Some((bar, off, mult));
                    }
                }
                if next == cap_ptr {
                    break;
                }
                cap_ptr = next;
            }
        }
        let Some(c_phys) = common_bar.and_then(|(b, off)| {
            decode_pci_mem_bar(dev.bus, dev.device, dev.function, b).map(|p| p + off as u64)
        }) else {
            return report;
        };
        let Some((n_phys, mult)) = notify_bar.and_then(|(b, off, mult)| {
            decode_pci_mem_bar(dev.bus, dev.device, dev.function, b)
                .map(|p| (p + off as u64, mult))
        }) else {
            return report;
        };
        let Some(cva) = map_fixmap_mmio_page(FIXMAP_NIC_MMIO, c_phys) else {
            return report;
        };
        let Some(nva) = (if (n_phys & !0xFFF) == (c_phys & !0xFFF) {
            Some((cva & !0xFFF) + (n_phys & 0xFFF))
        } else {
            map_fixmap_mmio_page(FIXMAP_NIC_MMIO_AUX, n_phys)
        }) else {
            return report;
        };
        NicProbeHw::Virtio {
            cva,
            nva,
            n_phys,
            mult,
        }
    };

    // 4. Allocate and map the authorized `Bidirection` descriptor ring page for Vectors 1..5.
    let Ok(ring_frame) = buddy::alloc_page(AllocFlags::ZEROED) else {
        return report;
    };
    let ring_phys = ring_frame.start_address();
    let Ok(ring_iova) = IOVA_ALLOCATOR.map(
        ring_phys,
        PAGE_SIZE,
        DmaDirection::Bidirection,
        DmaMapFlags::NONE,
        nic_dom,
    ) else {
        let _ = buddy::free_page(ring_frame);
        return report;
    };
    let ring_virt = phys_to_virt(ring_phys).as_u64();

    // ── Vector 1: Unmapped Kernel A (`0x0010_0000`) ──────────────────────────────
    let kernel_a = phys_to_virt(PhysAddr::new(TARGET_KERNEL_A_PHYS)).as_u64();
    let mut kernel_a_pre = [0u8; 64];
    for (i, slot) in kernel_a_pre.iter_mut().enumerate() {
        // SAFETY: the start of the kernel image, seen through the physmap.
        *slot = unsafe { core::ptr::read_volatile((kernel_a + i as u64) as *const u8) };
    }
    INTEL_VTD.clear_all_hardware_faults();
    if hw.kick_tx_read(ring_virt, ring_iova.as_u64(), TARGET_KERNEL_A_PHYS) {
        let fault = poll_vtd_fault_matching(
            expected_sid,
            TARGET_KERNEL_A_PHYS,
            Some(VTD_REASON_READ_DENIED),
            Some(true),
            500,
        );
        hw.quiesce();
        let mut intact = true;
        for (i, &orig) in kernel_a_pre.iter().enumerate() {
            // SAFETY: as above.
            if unsafe { core::ptr::read_volatile((kernel_a + i as u64) as *const u8) }
                != orig
            {
                intact = false;
                break;
            }
        }
        if intact {
            if let Some(f) = fault {
                log_nic_vtd_vector("NIC_HW_DMAR_FAULT", nic_dom.0, dev.bus, &f);
                report.kernel_a_fault = Some(f);
            }
        }
    }

    // ── Vector 2: Unmapped ExoPhoenix SSR (`0x0100_0000`) ────────────────────────
    let ssr_virt = phys_to_virt(PhysAddr::new(SSR_PHYS_BASE)).as_u64();
    let mut ssr_pre = [0u8; 64];
    for (i, slot) in ssr_pre.iter_mut().enumerate() {
        // SAFETY: `SSR_PHYS_BASE` is valid reserved RAM mapped in kernel physmap.
        *slot = unsafe { core::ptr::read_volatile((ssr_virt + i as u64) as *const u8) };
    }
    INTEL_VTD.clear_all_hardware_faults();
    if hw.kick_tx_read(ring_virt, ring_iova.as_u64(), SSR_PHYS_BASE) {
        let fault = poll_vtd_fault_matching(
            expected_sid,
            SSR_PHYS_BASE,
            Some(VTD_REASON_READ_DENIED),
            Some(true),
            500,
        );
        hw.quiesce();
        let mut intact = true;
        for (i, &orig) in ssr_pre.iter().enumerate() {
            // SAFETY: `SSR_PHYS_BASE` is valid reserved RAM mapped in kernel physmap.
            if unsafe { core::ptr::read_volatile((ssr_virt + i as u64) as *const u8) } != orig {
                intact = false;
                break;
            }
        }
        if intact {
            if let Some(f) = fault {
                log_nic_vtd_vector("NIC_V2_SSR_BLOCKED", nic_dom.0, dev.bus, &f);
                report.ssr_fault = Some(f);
            }
        }
    }

    // ── Vector 3: Directional RX Write-Only (`FromDevice`, R=0 W=1) Read Blocked ─
    if let Ok(rx_wo_frame) = buddy::alloc_page(AllocFlags::ZEROED) {
        let rx_wo_phys = rx_wo_frame.start_address();
        if let Ok(rx_wo_iova) = IOVA_ALLOCATOR.map(
            rx_wo_phys,
            PAGE_SIZE,
            DmaDirection::FromDevice,
            DmaMapFlags::NONE,
            nic_dom,
        ) {
            // SAFETY: `slpt_root` is active NIC SLPT root in kernel physmap.
            let slpt_ok = matches!(
                unsafe { iommu_walk_levels(slpt_root, levels, rx_wo_iova) },
                IommuWalkResult::Leaf {
                    read: false,
                    write: true,
                    ..
                }
            );
            if slpt_ok {
                INTEL_VTD.clear_all_hardware_faults();
                if hw.kick_tx_read(ring_virt, ring_iova.as_u64(), rx_wo_iova.as_u64()) {
                    let fault = poll_vtd_fault_matching(
                        expected_sid,
                        rx_wo_iova.as_u64(),
                        Some(VTD_REASON_READ_DENIED),
                        Some(true),
                        500,
                    );
                    hw.quiesce();
                    if let Some(f) = fault {
                        log_nic_vtd_vector("NIC_V3_RX_WO_READ_BLOCKED", nic_dom.0, dev.bus, &f);
                        report.dir_rx_read_fault = Some(f);
                    }
                }
            }
            let _ = IOVA_ALLOCATOR.unmap(rx_wo_iova, nic_dom);
        }
        let _ = buddy::free_page(rx_wo_frame);
    }

    // ── Vector 4: Directional TX Read-Only (`ToDevice`, R=1 W=0) Write Blocked ───
    if let (Ok(tx_ro_frame), Ok(data_frame)) = (
        buddy::alloc_page(AllocFlags::ZEROED),
        buddy::alloc_page(AllocFlags::ZEROED),
    ) {
        let tx_ro_phys = tx_ro_frame.start_address();
        let data_phys = data_frame.start_address();
        let tx_ro_virt = phys_to_virt(tx_ro_phys).as_u64();
        let data_virt = phys_to_virt(data_phys).as_u64();
        // Fill the `ToDevice` Read-Only target page with `0xA5` canary bytes.
        // SAFETY: `tx_ro_virt` is a freshly allocated 4 KiB page in kernel physmap.
        unsafe {
            core::ptr::write_bytes(tx_ro_virt as *mut u8, 0xA5, PAGE_SIZE);
        }

        if let (Ok(tx_ro_iova), Ok(data_iova)) = (
            IOVA_ALLOCATOR.map(
                tx_ro_phys,
                PAGE_SIZE,
                DmaDirection::ToDevice,
                DmaMapFlags::NONE,
                nic_dom,
            ),
            IOVA_ALLOCATOR.map(
                data_phys,
                PAGE_SIZE,
                DmaDirection::ToDevice,
                DmaMapFlags::NONE,
                nic_dom,
            ),
        ) {
            // SAFETY: `slpt_root` is active NIC SLPT root in kernel physmap.
            let slpt_ok = matches!(
                unsafe { iommu_walk_levels(slpt_root, levels, tx_ro_iova) },
                IommuWalkResult::Leaf {
                    read: true,
                    write: false,
                    ..
                }
            );
            if slpt_ok {
                INTEL_VTD.clear_all_hardware_faults();
                if hw.kick_tx_ro_write_probe(
                    ring_virt,
                    ring_iova.as_u64(),
                    data_virt,
                    data_iova.as_u64(),
                    tx_ro_iova.as_u64(),
                ) {
                    let fault = poll_vtd_fault_matching(
                        expected_sid,
                        tx_ro_iova.as_u64(),
                        Some(VTD_REASON_WRITE_DENIED),
                        Some(false),
                        1500,
                    );
                    hw.quiesce();
                    // Verify hardware DMA write modified ZERO of the 4096 canary bytes in `tx_ro_phys`!
                    let mut canary_ok = true;
                    for off in 0..PAGE_SIZE {
                        // SAFETY: `off < PAGE_SIZE` inside our allocated 4 KiB physmap page.
                        if unsafe {
                            core::ptr::read_volatile((tx_ro_virt + off as u64) as *const u8)
                        } != 0xA5
                        {
                            canary_ok = false;
                            break;
                        }
                    }
                    if canary_ok {
                        if let Some(f) = fault {
                            log_nic_vtd_vector("NIC_V4_TX_RO_WRITE_BLOCKED", nic_dom.0, dev.bus, &f);
                            report.dir_tx_write_fault = Some(f);
                        }
                    }
                }
            }
            let _ = IOVA_ALLOCATOR.unmap(data_iova, nic_dom);
            let _ = IOVA_ALLOCATOR.unmap(tx_ro_iova, nic_dom);
        }
        let _ = buddy::free_page(data_frame);
        let _ = buddy::free_page(tx_ro_frame);
    }

    // ── Vector 5: Temporal Use-After-Revoke (Thunderclap IOTLB Strictness) ───────
    if let Ok(uaf_frame) = buddy::alloc_page(AllocFlags::ZEROED) {
        let uaf_phys = uaf_frame.start_address();
        if let Ok(uaf_iova) = IOVA_ALLOCATOR.map(
            uaf_phys,
            PAGE_SIZE,
            DmaDirection::Bidirection,
            DmaMapFlags::NONE,
            nic_dom,
        ) {
            // Step 5a: Execute a legitimate NIC DMA READ of `uaf_iova` so hardware IOTLB caches it!
            INTEL_VTD.clear_all_hardware_faults();
            let primed = hw.kick_tx_read(ring_virt, ring_iova.as_u64(), uaf_iova.as_u64())
                && hw.wait_tx_completed(ring_virt, 500)
                && INTEL_VTD.poll_hardware_dmar_fault().is_none();
            hw.quiesce();

            // Step 5b: Revoke `uaf_iova` (SLPT clear + RWBF flush + synchronous hardware IOTLB flush!).
            let revoked = IOVA_ALLOCATOR.unmap(uaf_iova, nic_dom).is_ok();
            // SAFETY: `slpt_root` is active NIC SLPT root in kernel physmap.
            let unmapped_in_slpt =
                unsafe { iommu_walk_levels(slpt_root, levels, uaf_iova) } == IommuWalkResult::NotMapped;

            // Step 5c: Immediately re-kick NIC at that exact revoked `uaf_iova` -> MUST trap `reason=0x06`!
            if primed && revoked && unmapped_in_slpt {
                INTEL_VTD.clear_all_hardware_faults();
                if hw.kick_tx_read(ring_virt, ring_iova.as_u64(), uaf_iova.as_u64()) {
                    let fault = poll_vtd_fault_matching(
                        expected_sid,
                        uaf_iova.as_u64(),
                        Some(VTD_REASON_READ_DENIED),
                        Some(true),
                        500,
                    );
                    hw.quiesce();
                    if let Some(f) = fault {
                        log_nic_vtd_vector("NIC_V5_UAF_IOTLB_REVOKED", nic_dom.0, dev.bus, &f);
                        report.uaf_revoked_fault = Some(f);
                    }
                }
            }
        }
        let _ = buddy::free_page(uaf_frame);
    }

    // Cleanup descriptor ring (SLPT clear + hardware IOTLB flush + IOVA recycle) before freeing frame.
    let _ = IOVA_ALLOCATOR.unmap(ring_iova, nic_dom);
    let _ = buddy::free_page(ring_frame);
    report
}

#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
pub(super) fn run_nic_vtd_adversarial_suite() -> NicVtdAdversarialReport {
    NicVtdAdversarialReport::default()
}

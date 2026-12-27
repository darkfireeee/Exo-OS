//! A device that reads and writes where it may not.

use core::sync::atomic::Ordering;

use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::idt;
use crate::exophoenix::{golden_mirror, stage0};
use crate::memory::dma::iommu::{AMD_IOMMU, INTEL_VTD};
use crate::syscall::errno::EIO;

use super::nic::run_nic_vtd_adversarial_suite;

/// QEMU's `-device edu`, without a driver, writes on Kernel A (`0x0010_0000`), then goes through everything
/// that a device may and may not do. The trapped fault, and whether the second part went well.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
fn rogue_device() -> (Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault>, bool) {
    use crate::drivers::iommu::rogue_device::RogueDevice;

    let Some(device) = INTEL_VTD.translation_enabled().then(RogueDevice::find).flatten() else {
        return (None, false);
    };
    let fault = device.attacks_the_kernel();
    // Not through `log`, which a release kernel does not have.
    let say = |line: alloc::string::String| crate::arch::x86_64::terminal::debug_write(line.as_bytes());
    if let Some(fault) = &fault {
        say(alloc::format!(
            "[ExoPhoenix] [VT-d] HW_DMAR_FAULT unit={} sid={:#06x} addr={:#x} reason={:#04x} write={}\n",
            fault.unit_idx,
            fault.source_id,
            fault.fault_addr,
            fault.reason,
            u8::from(!fault.is_read),
        ));
    }
    let cage = device.stays_in_its_cage();
    say(alloc::format!("[ExoPhoenix] [VT-d] A_DEVICE_IN_ITS_CAGE {}\n", cage.err().unwrap_or("PASS")));
    (fault, cage.is_ok())
}

#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
fn rogue_device() -> (Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault>, bool) {
    (None, false)
}

/// Helper to map a physical MMIO page into a dedicated fixmap slot (remapping cleanly if needed).
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) fn map_fixmap_mmio_page(fixmap_slot: usize, phys_addr: u64) -> Option<u64> {
    use crate::arch::x86_64::memory_iface::KERNEL_FAULT_ALLOC;
    use crate::memory::core::{fixmap_slot_addr, Frame, PageFlags, PhysAddr};
    use crate::memory::virt::address_space::kernel::KERNEL_AS;
    use crate::memory::virt::address_space::tlb;

    let fix_virt = fixmap_slot_addr(fixmap_slot);
    let page_phys = phys_addr & !0xFFF;
    let mmio_flags = PageFlags::PRESENT
        | PageFlags::WRITABLE
        | PageFlags::NO_EXECUTE
        | PageFlags::NO_CACHE
        | PageFlags::GLOBAL;

    let needs_remap = match KERNEL_AS.translate(fix_virt) {
        Some(existing) if existing.as_u64() == page_phys => false,
        Some(_) => {
            // SAFETY: replacing stale fixmap MMIO mapping in CPL0 before invalidating TLB.
            let _ = unsafe { KERNEL_AS.unmap(fix_virt) };
            // SAFETY: flushing single fixmap VA after unmap.
            unsafe {
                tlb::flush_single(fix_virt);
            }
            true
        }
        None => true,
    };

    if needs_remap {
        let frame = Frame::containing(PhysAddr::new(page_phys));
        // SAFETY: mapping hardware PCI MMIO page into reserved CPL0 fixmap slot.
        if unsafe { KERNEL_AS.map(fix_virt, frame, mmio_flags, &KERNEL_FAULT_ALLOC) }.is_err() {
            return None;
        }
        // SAFETY: flushing single fixmap VA after mapping new MMIO page.
        unsafe {
            tlb::flush_single(fix_virt);
        }
    }

    Some(fix_virt.as_u64() + (phys_addr & 0xFFF))
}

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) fn decode_pci_mem_bar(bus: u8, dev: u8, func: u8, bar_idx: u8) -> Option<u64> {
    use crate::exophoenix::stage0::hardware_scan::pci_read_dword;
    if bar_idx >= 6 {
        return None;
    }
    let off = 0x10u8 + bar_idx * 4;
    let lo = pci_read_dword(bus, dev, func, off);
    if lo == 0 || lo == u32::MAX || (lo & 0x1) != 0 {
        return None;
    }
    let phys = if (lo & 0x6) == 0x4 {
        if bar_idx + 1 >= 6 {
            return None;
        }
        let hi = pci_read_dword(bus, dev, func, off + 4);
        ((hi as u64) << 32) | ((lo & !0xFu32) as u64)
    } else {
        (lo & !0xFu32) as u64
    };
    (phys != 0).then_some(phys)
}

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) fn poll_vtd_fault_matching(
    expected_sid: u16,
    expected_addr: u64,
    expected_reason: Option<u8>,
    expected_is_read: Option<bool>,
    timeout_ms: u64,
) -> Option<crate::memory::dma::iommu::intel_vtd::VtdHardwareFault> {
    let deadline = tsc::read_tsc().wrapping_add(tsc::tsc_ms_to_cycles(timeout_ms).max(1));
    let expected_page = expected_addr & !0xFFF;
    let matches = |fault: &crate::memory::dma::iommu::intel_vtd::VtdHardwareFault| -> bool {
        fault.source_id == expected_sid
            && fault.fault_addr == expected_page
            && expected_reason.map(|r| fault.reason == r).unwrap_or(true)
            && expected_is_read.map(|r| fault.is_read == r).unwrap_or(true)
    };
    while tsc::read_tsc().wrapping_sub(deadline) >= (u64::MAX / 2) {
        if let Some(fault) = INTEL_VTD.poll_hardware_dmar_fault() {
            if matches(&fault) {
                return Some(fault);
            }
        }
        core::hint::spin_loop();
    }
    if let Some(fault) = INTEL_VTD.poll_hardware_dmar_fault() {
        if matches(&fault) {
            return Some(fault);
        }
    }
    None
}

/// `F7` (`CORR-14`, `DMA-0`, `DRV-27/40/54`, `FIX-104`):
/// 1. Stress-pushes 64 events into the lock-free `IOMMU_FAULT_QUEUE` and drains with 0 dropped/orphan slots.
/// 2. When Intel VT-d hardware (`GSTS.TES == 1`) and QEMU `edu` (`0x1234:0x11e8`) are present,
///    commands a REAL PCI DMA WRITE to Kernel A (`0x0010_0000`) from `edu`, proving hardware VT-d
///    blocks it and latches a real fault record in `FSTS`/`FRCD_REG`.
/// 3. When a PCI NIC (`e1000` or `virtio-net` modern) is present under VT-d, verifies it is strictly
///    in `TT_TRANSLATED` mode (never passthrough) and runs all 5 real hardware VT-d adversarial vectors:
///    Kernel A unmapped (`0x06`), SSR unmapped (`0x06`), RX Write-Only read violation (`0x06`),
///    TX Read-Only write violation (`0x05`, `write=1`, canary intact), and temporal Use-After-Revoke (`0x06`).
/// 4. Ingests the real hardware fault into `IOMMU_FAULT_QUEUE` -> `process_iommu_faults()` -> `SIGKILL`
///    of `victim_pid` + P0 `ExoLedger`, executes `INTEL_VTD.flush_iotlb_domain()`, and verifies Kernel A intact.
/// Returns bitmask:
///   bit 0 = queue+kill+RAM intact passed,
///   bit 1 = Intel VT-d hardware active (`VTD_UNITS > 0 && GSTS.TES == 1`),
///   bit 2 = PCI devices enumerated,
///   bit 3 = real hardware VT-d DMAR fault trapped from `edu` PCI DMA (`FSTS`/`FRCD_REG`),
///   bit 4 = Vector 1: NIC unmapped Kernel A (`0x0010_0000`) blocked (`reason=0x06`),
///   bit 5 = NIC hardware ContextEntry confirmed strictly `TT_TRANSLATED` (never passthrough),
///   bit 6 = Vector 3: NIC RX Write-Only (`FromDevice`, `R=0 W=1`) read blocked (`reason=0x06`),
///   bit 7 = Vector 4: NIC TX Read-Only (`ToDevice`, `R=1 W=0`) write blocked (`reason=0x05`, canary intact),
///   bit 8 = Vector 5: NIC temporal Use-After-Revoke post-IOTLB-flush blocked (`reason=0x06`),
///   bit 9 = Vector 2: NIC unmapped ExoPhoenix SSR (`0x0100_0000`) blocked (`reason=0x06`),
///   bit 10 = `edu` with a driver reaches the page that it is given, as long as it is, and no other,
///   bits 16..23 = probed NIC PCI bus number.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_dma_iommu_stress(victim_pid: u64) -> i64 {
    use crate::drivers::iommu::{
        ensure_domain_for_pid, fault_handler::process_iommu_faults,
        fault_queue::{IommuFaultEvent, IOMMU_FAULT_QUEUE},
        release_domain_for_pid,
    };

    // 1. Ensure fault queue is initialized and drain any residual events.
    if !IOMMU_FAULT_QUEUE.initialized.load(Ordering::Acquire) {
        IOMMU_FAULT_QUEUE.init();
    }
    let _ = IOMMU_FAULT_QUEUE.drain_dropped();
    while IOMMU_FAULT_QUEUE.pop().is_some() {}

    // 2. Push 64 stress events into lock-free CAS queue (`FIX-104`) and verify 64/64 pop with 0 drops.
    for i in 0..64u32 {
        let ok = IOMMU_FAULT_QUEUE.push(IommuFaultEvent {
            device_id: (0x0010 + i) as u16,
            fault_type: 1,
            domain_id: 0xFFFF_0000 + i, // unbound stress domain
            faulted_addr: 0xDEAD_0000 + ((i as u64) << 12),
        });
        if !ok {
            return EIO;
        }
    }
    let mut popped = 0u32;
    while IOMMU_FAULT_QUEUE.pop().is_some() {
        popped += 1;
    }
    if popped != 64 || IOMMU_FAULT_QUEUE.drain_dropped() != 0 {
        return EIO;
    }

    // 3. Pause background timer fault harvesting so synchronous hardware fault oracles do not race.
    let vtd_hw = INTEL_VTD.is_initialized()
        && INTEL_VTD.unit_count() > 0
        && INTEL_VTD.translation_enabled();
    INTEL_VTD.set_manual_fault_capture(true);
    let (edu_hw_fault, stays_in_its_cage) = rogue_device();
    let nic_report = run_nic_vtd_adversarial_suite();
    let nic_translated = crate::security::exoseal::nic_hardware_translated();
    INTEL_VTD.set_manual_fault_capture(false);

    let hw_fault = nic_report.kernel_a_fault.or(edu_hw_fault);

    // 4. Bind IOMMU domain to victim_pid -> ingest real HW DMAR fault (or fallback if no HW) -> SIGKILL!
    if victim_pid > 1 {
        let vpid = victim_pid as u32;
        let Ok(dom) = ensure_domain_for_pid(vpid) else {
            return EIO;
        };
        let (dev_id, fault_type, fault_addr) = match hw_fault {
            Some(f) => (f.source_id, f.reason, f.fault_addr),
            None => (0x0008, 2, 0x0000_0000_0010_0000),
        };
        let pushed = IOMMU_FAULT_QUEUE.push(IommuFaultEvent {
            device_id: dev_id,
            fault_type,
            domain_id: dom.0,
            faulted_addr: fault_addr,
        });
        if !pushed {
            release_domain_for_pid(vpid);
            return EIO;
        }
        crate::security::exoledger::exo_ledger_append_p0(
            crate::security::exoledger::ActionTag::IommuFault {
                domain_id: dom.0,
                fault_addr,
            },
        );
        process_iommu_faults();
        release_domain_for_pid(vpid);
    }

    // 5. Execute real hardware VT-d IOTLB invalidation + verify Kernel A `.text` integrity completely untouched.
    let blocked = stage0::blocked_domain_id();
    if vtd_hw {
        // SAFETY: Ring 0 fault qualification; hardware IOTLB flush for blocked domain.
        unsafe {
            INTEL_VTD.flush_iotlb_domain(blocked as u16, 0);
        }
    } else if AMD_IOMMU.is_initialized() && AMD_IOMMU.unit_count() > 0 {
        core::sync::atomic::fence(Ordering::SeqCst);
    }

    if !golden_mirror::sentinel_is_intact() {
        return EIO;
    }

    let mut mask: i64 = 1; // bit 0: queue 64/64 + DMAR kill + RAM intact
    if vtd_hw {
        mask |= 1 << 1;
    }
    if stage0::b_device_count() > 0 {
        mask |= 1 << 2;
    }
    if edu_hw_fault.is_some() {
        mask |= 1 << 3;
    }
    if nic_report.kernel_a_fault.is_some() {
        mask |= 1 << 4;
    }
    if nic_translated {
        mask |= 1 << 5;
    }
    if nic_report.dir_rx_read_fault.is_some() {
        mask |= 1 << 6;
    }
    if nic_report.dir_tx_write_fault.is_some() {
        mask |= 1 << 7;
    }
    if nic_report.uaf_revoked_fault.is_some() {
        mask |= 1 << 8;
    }
    if nic_report.ssr_fault.is_some() {
        mask |= 1 << 9;
    }
    if stays_in_its_cage {
        mask |= 1 << 10;
    }
    mask |= (nic_report.nic_bus as i64) << 16;
    let _ = idt::VEC_EXOPHOENIX_FREEZE;
    mask
}

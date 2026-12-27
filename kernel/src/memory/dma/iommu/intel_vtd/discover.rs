//! Finds the units at boot and starts them.

use core::sync::atomic::{compiler_fence, Ordering};

use crate::memory::core::types::PhysAddr;
use super::dmar::{MAX_DMAR_TABLE_LEN, parse_dmar_table_bytes};
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::tables::STATIC_CONTEXT_BUSES;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::tables::VTD_CONTEXT_TABLES;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::tables::VTD_ROOT_TABLE;
use super::tables::{ContextTable, RootTable, vtd_clflush_if_incoherent};
use super::vtd::INTEL_VTD;

/// Identifies PCI network controllers (class `0x02` or VirtIO-Net legacy/modern IDs).
///
/// They share one translated SLPT domain (`TT_TRANSLATED`), limited to authorized `NetGrant` DMA
/// buffers (+ validated ACPI RMRR if any). Every other device has its own: `drivers/iommu/confine.rs`.
#[inline]
pub const fn is_pci_network_device(vendor_id: u16, device_id: u16, class_code: u8) -> bool {
    class_code == 0x02 || (vendor_id == 0x1AF4 && (device_id == 0x1000 || device_id == 0x1041))
}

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
/// where no device is present, enables hardware DMA translation (`GCMD.SRTP` + `GCMD.TE`), and
/// initializes `INTEL_VTD`. From then on a device reaches nothing, until somebody confines it to what
/// it needs. None is let through: hardware that cannot do it (`ECAP.PT` clear) loses nothing.
///
/// Returns the number of hardware DRHD units registered.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub fn init_from_acpi_dmar(dmar_phys: u64) -> usize {
    use core::fmt::Write;
    use crate::arch::x86_64::acpi::parser::{
        acpi_phys_accessible, acpi_phys_ptr, acpi_read_unaligned, SdtHeader,
    };
    use crate::arch::x86_64::memory_iface::KERNEL_FAULT_ALLOC;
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

    let mut tes_enabled = false;
    {
        // SAFETY: single-threaded Stage0 bootstrap before `INTEL_VTD.global_init()`.
        unsafe {
            let rt = &mut *core::ptr::addr_of_mut!(VTD_ROOT_TABLE);
            let ctxs = &mut *core::ptr::addr_of_mut!(VTD_CONTEXT_TABLES);
            rt.zero();

            // True hardware DENY-BY-DEFAULT across all 256 PCI buses (`0..=255`): every device
            // starts as `ContextEntry::EMPTY`.
            for bus in 0..STATIC_CONTEXT_BUSES {
                ctxs[bus].zero();
                let ctx_va = VirtAddr::new(&ctxs[bus] as *const ContextTable as u64);
                let ctx_pa = KERNEL_AS
                    .translate(ctx_va)
                    .unwrap_or(PhysAddr::new(ctx_va.as_u64()));
                rt.entries[bus].set_context_table(ctx_pa);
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
        "[ExoPhoenix] [VT-d] DRHD={} rmrr={} phys={:#x} ver={:#x} aw={} pt={} sc={} cm={} coh={} rwbf={} tes={} let_through=0",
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
    );
    crate::arch::x86_64::terminal::debug_write(&msg.buf[..msg.len]);

    registered
}

#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
pub fn init_from_acpi_dmar(_dmar_phys: u64) -> usize {
    0
}

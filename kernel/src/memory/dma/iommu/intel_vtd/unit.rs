//! One remapping unit: its registers, its caches and its faults.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::memory::core::types::PhysAddr;
use super::dmar::{DmarDeviceScope, DmarDrhdEntry, MAX_DMAR_SCOPES};
use super::regs::{VtdHardwareFault, gcmd_bits, vtd_regs};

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
    pub(super) const fn new_uninit() -> Self {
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
    pub(super) unsafe fn read32(&self, offset: usize) -> u32 {
        let ptr = (self.mmio_base + offset as u64) as *const u32;
        core::ptr::read_volatile(ptr)
    }

    /// Reads a 64-bit DMAR MMIO register.
    ///
    /// # Safety
    /// `mmio_base` must be mapped and accessible.
    pub(super) unsafe fn read64(&self, offset: usize) -> u64 {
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
    pub(super) unsafe fn write64(&self, offset: usize, val: u64) {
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

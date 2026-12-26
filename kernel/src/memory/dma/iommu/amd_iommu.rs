// kernel/src/memory/dma/iommu/amd_iommu.rs
//
// AMD IOMMU driver (IOMMU Technology for AMD64).
// Reference: AMD IOMMU Architecture Specification, Rev 3.05.
// LAYER 0 — no external dependencies.

use crate::memory::core::types::PhysAddr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// AMD IOMMU MMIO OFFSETS
// ─────────────────────────────────────────────────────────────────────────────

pub mod amd_iommu_regs {
    pub const CMD_BUF_HEAD: usize = 0x2000; // Command Buffer Head Pointer
    pub const CMD_BUF_TAIL: usize = 0x2008; // Command Buffer Tail Pointer
}

// ─────────────────────────────────────────────────────────────────────────────
// AMD IOMMU COMMAND
// ─────────────────────────────────────────────────────────────────────────────

/// An AMD IOMMU command (16 bytes).
#[repr(C, align(16))]
#[derive(Copy, Clone)]
pub struct AmdIommuCmd {
    pub dw0: u64,
    pub dw1: u64,
}

impl AmdIommuCmd {
    pub const OPCODE_COMPLETION_WAIT: u64 = 0x01;
    pub const OPCODE_INVAL_IOMMU_PAGES: u64 = 0x03;

    /// Command: IOMMU Pages Invalidation (entire domain).
    pub fn invalidate_iommu_all(domain_id: u16) -> Self {
        AmdIommuCmd {
            dw0: (Self::OPCODE_INVAL_IOMMU_PAGES << 60) | ((domain_id as u64) << 32) | (1 << 0), // S (Size) = all pages
            dw1: 0x7FFFFFFF_FFFFF000 | 1, // Addr=0, S=1
        }
    }

    /// Command: Completion Wait (synchronization).
    pub fn completion_wait(store_addr: u64, data: u64) -> Self {
        AmdIommuCmd {
            dw0: (Self::OPCODE_COMPLETION_WAIT << 60) | (store_addr & !7u64) | (1 << 0), // S=1 (store)
            dw1: data,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// AMD IOMMU CONTROLLER
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_AMD_IOMMU: usize = 4;
/// Command Buffer capacity (4096 entries x 16 bytes = 64 KiB).
pub const CMD_BUF_CAPACITY: usize = 4096;

pub struct AmdIommuUnit {
    pub mmio_base: u64,
    pub ext_feat: u64,
    pub devtab_phys: AtomicU64,
    pub cmdbuf_phys: AtomicU64,
    pub enabled: AtomicBool,
}

impl AmdIommuUnit {
    const fn new_uninit() -> Self {
        AmdIommuUnit {
            mmio_base: 0,
            ext_feat: 0,
            devtab_phys: AtomicU64::new(0),
            cmdbuf_phys: AtomicU64::new(0),
            enabled: AtomicBool::new(false),
        }
    }

    unsafe fn read64(&self, offset: usize) -> u64 {
        let ptr = (self.mmio_base + offset as u64) as *const u64;
        core::ptr::read_volatile(ptr)
    }

    unsafe fn write64(&self, offset: usize, val: u64) {
        let ptr = (self.mmio_base + offset as u64) as *mut u64;
        core::ptr::write_volatile(ptr, val);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// FIX-19: Submits a 16-byte command to the AMD-Vi Command Buffer ring and waits
    /// (bounded) for the hardware head pointer to advance.
    ///
    /// # Safety
    /// Unit MMIO and Command Buffer must be mapped and enabled.
    pub unsafe fn submit_command(&self, cmd: AmdIommuCmd) -> bool {
        let cmdbuf_pa = self.cmdbuf_phys.load(Ordering::Acquire);
        if !self.is_enabled() || self.mmio_base == 0 || cmdbuf_pa == 0 {
            return false;
        }
        let ring_bytes = (CMD_BUF_CAPACITY * core::mem::size_of::<AmdIommuCmd>()) as u64;
        let tail = self.read64(amd_iommu_regs::CMD_BUF_TAIL) & 0x7FF0;
        let next_tail = (tail + 16) % ring_bytes;
        let cmdbuf_va = crate::memory::phys_to_virt(PhysAddr::new(cmdbuf_pa)).as_u64();
        core::ptr::write_volatile((cmdbuf_va + tail) as *mut AmdIommuCmd, cmd);
        core::sync::atomic::fence(Ordering::SeqCst);
        self.write64(amd_iommu_regs::CMD_BUF_TAIL, next_tail);

        let mut timeout = 1_000_000u32;
        while timeout > 0 {
            let head = self.read64(amd_iommu_regs::CMD_BUF_HEAD) & 0x7FF0;
            if head == next_tail {
                return true;
            }
            core::hint::spin_loop();
            timeout -= 1;
        }
        false
    }
}

pub struct AmdIommuController {
    units: [AmdIommuUnit; MAX_AMD_IOMMU],
    unit_count: AtomicU32,
    initialized: AtomicBool,
}

unsafe impl Sync for AmdIommuController {}
unsafe impl Send for AmdIommuController {}

impl AmdIommuController {
    const fn new() -> Self {
        AmdIommuController {
            units: [
                AmdIommuUnit::new_uninit(),
                AmdIommuUnit::new_uninit(),
                AmdIommuUnit::new_uninit(),
                AmdIommuUnit::new_uninit(),
            ],
            unit_count: AtomicU32::new(0),
            initialized: AtomicBool::new(false),
        }
    }

    pub fn unit_count(&self) -> usize {
        self.unit_count.load(Ordering::Relaxed) as usize
    }
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// FIX-19: Invalidates IOMMU pages for `domain_id` and issues `COMPLETION_WAIT`
    /// across all enabled AMD-Vi units (replaces empty `fence(SeqCst)` stub).
    ///
    /// # Safety
    /// CPL 0, AMD IOMMU initialized.
    pub unsafe fn flush_domain_and_devtab(&self, domain_id: u16) {
        if !self.is_initialized() {
            return;
        }
        let count = self.unit_count().min(MAX_AMD_IOMMU);
        for i in 0..count {
            let unit = &self.units[i];
            if !unit.is_enabled() {
                continue;
            }
            let _ = unit.submit_command(AmdIommuCmd::invalidate_iommu_all(domain_id));
            let _ = unit.submit_command(AmdIommuCmd::completion_wait(0, 0));
        }
        core::sync::atomic::fence(Ordering::SeqCst);
    }
}

pub static AMD_IOMMU: AmdIommuController = AmdIommuController::new();

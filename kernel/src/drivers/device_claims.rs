//! # drivers/device_claims.rs
//!
//! Registration and management of PCI and MMIO device claims.
//! Source: GI-03_Drivers_IRQ_DMA.md §6
//!
//! TOCTOU Protection (CORR-32): The write lock is acquired *before* any check.
//! 0 STUBS, 0 TODO.

use alloc::vec::Vec;
use spin::RwLock;

use crate::arch::x86_64::boot::memory_map::{MemoryRegionType, MEMORY_MAP, MEMORY_REGION_COUNT};
use crate::arch::x86_64::irqs_off;
use crate::memory::core::{types::PhysAddr, PAGE_SIZE};
use crate::process::core::pid::Pid;
use crate::process::PROCESS_REGISTRY;

/// Device claim error
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimError {
    NotInHardwareRegion,
    PhysIsRam,
    AlreadyClaimed,
    PermissionDenied,
    TableFull,
}

#[derive(Clone, Copy, Debug)]
pub struct PciBdf {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
}

impl PartialEq for PciBdf {
    fn eq(&self, other: &Self) -> bool {
        self.bus == other.bus && self.dev == other.dev && self.func == other.func
    }
}

pub struct DeviceClaim {
    pub phys_base: PhysAddr,
    pub size: usize,
    pub owner_pid: Pid,
    pub generation: u64,
    pub bdf: Option<PciBdf>,
}

impl DeviceClaim {
    pub fn overlaps(&self, base: PhysAddr, sz: usize) -> bool {
        let self_end = self.phys_base.as_u64().saturating_add(self.size as u64);
        let req_end = base.as_u64().saturating_add(sz as u64);
        !(self_end <= base.as_u64() || req_end <= self.phys_base.as_u64())
    }
}

pub static DEVICE_CLAIMS: RwLock<Vec<DeviceClaim>> = RwLock::new(Vec::new());

fn checked_range(base: PhysAddr, size: usize) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }

    let start = base.as_u64();
    let end = start.checked_add(size as u64)?;
    Some((start, end))
}

/// Only a server of the system asks for a device: see `syscall/table/drivers.rs` for which one may ask for what.
fn may_claim(pid: Pid) -> bool {
    pid == Pid::IDLE || crate::security::can_inject_src_pid(pid)
}

fn md_mmio_whitelist_contains(base: PhysAddr, size: usize) -> bool {
    let Some((start, end)) = checked_range(base, size) else {
        return false;
    };

    unsafe {
        MEMORY_MAP[..MEMORY_REGION_COUNT].iter().any(|region| {
            start >= region.base
                && end <= region.end()
                && matches!(region.region_type, MemoryRegionType::Reserved)
        })
    }
}

fn md_is_ram_region(base: PhysAddr, size: usize) -> bool {
    let Some((start, end)) = checked_range(base, size) else {
        return false;
    };

    unsafe {
        MEMORY_MAP[..MEMORY_REGION_COUNT].iter().any(|region| {
            matches!(
                region.region_type,
                MemoryRegionType::Usable | MemoryRegionType::KernelImage
            ) && start < region.end()
                && region.base < end
        })
    }
}

fn pci_bar_claim_contains(bdf: Option<PciBdf>, base: PhysAddr, size: usize) -> bool {
    bdf.map(|bdf| super::pci_cfg::pci_mmio_bar_contains(bdf, base, size))
        .unwrap_or(false)
}

fn get_process_generation(pid: Pid) -> u64 {
    PROCESS_REGISTRY
        .find_by_pid(pid)
        .map(|pcb| pcb.main_thread.0)
        .unwrap_or(pid.0 as u64)
}

/// One owner may map several BARs of the same PCI function; everything else is exclusive.
fn is_taken(claims: &[DeviceClaim], base: PhysAddr, size: usize, bdf: Option<PciBdf>, by: Pid) -> bool {
    claims.iter().any(|c| c.overlaps(base, size) || bdf.is_some() && c.bdf == bdf && c.owner_pid != by)
}

/// `sys_pci_claim` - TOCTOU Protection. (CORR-32)
pub fn sys_pci_claim(
    phys_base: PhysAddr,
    size: usize,
    driver_pid: u32,
    bdf: Option<PciBdf>,
    calling_pid: u32,
) -> Result<(), ClaimError> {
    let d_pid = Pid(driver_pid);
    let c_pid = Pid(calling_pid);

    // Capability check BEFORE lock (read-only, no TOCTOU here)
    if !may_claim(c_pid) {
        return Err(ClaimError::PermissionDenied);
    }

    // CORR-32: Lock BEFORE any region checks
    let _irq = irqs_off(); // Avoid deadlock if called in interrupt/softirq context
    let mut claims = DEVICE_CLAIMS.write();

    // All checks UNDER the lock
    if !md_mmio_whitelist_contains(phys_base, size) && !pci_bar_claim_contains(bdf, phys_base, size)
    {
        return Err(ClaimError::NotInHardwareRegion);
    }

    if md_is_ram_region(phys_base, size) {
        return Err(ClaimError::PhysIsRam);
    }

    if is_taken(&claims, phys_base, size, bdf, d_pid) {
        return Err(ClaimError::AlreadyClaimed);
    }
    // A driver sees whole pages: the registers of another card must not be there, whoever drives it.
    let is_packed = |own| super::pci_cfg::has_registers_of_another(own, phys_base.as_u64(), size as u64);
    if !size.is_multiple_of(PAGE_SIZE) && bdf.is_some_and(is_packed) {
        return Err(ClaimError::AlreadyClaimed);
    }

    let gen = get_process_generation(d_pid);
    claims.push(DeviceClaim {
        phys_base,
        size,
        owner_pid: d_pid,
        generation: gen,
        bdf,
    });

    Ok(())
}

pub fn claim_trusted_mmio_for_pid(
    phys_base: PhysAddr,
    size: usize,
    driver_pid: u32,
) -> Result<(), ClaimError> {
    if size == 0 || driver_pid == 0 {
        return Err(ClaimError::PermissionDenied);
    }

    let d_pid = Pid(driver_pid);
    let _irq = irqs_off();
    let mut claims = DEVICE_CLAIMS.write();

    if claims.iter().any(|claim| {
        claim.owner_pid == d_pid
            && claim.phys_base.as_u64() == phys_base.as_u64()
            && claim.size == size
    }) {
        return Ok(());
    }

    if claims.iter().any(|claim| claim.overlaps(phys_base, size)) {
        return Err(ClaimError::AlreadyClaimed);
    }

    let gen = get_process_generation(d_pid);
    claims.push(DeviceClaim {
        phys_base,
        size,
        owner_pid: d_pid,
        generation: gen,
        bdf: None,
    });

    Ok(())
}

/// Gives a PCI function to the kernel for good: no process can claim it, nor any of its
/// registers. Used for the disk that holds the root volume.
pub fn reserve_for_kernel(bdf: PciBdf, bars: &[super::PciBarInfo]) {
    const KERNEL: Pid = Pid(0);
    let _irq = irqs_off();
    let mut claims = DEVICE_CLAIMS.write();
    // The empty range reserves a function that only has I/O ports.
    let memory = bars.iter().filter(|bar| bar.kind == 0 && bar.phys != 0).map(|bar| (bar.phys, bar.size));
    claims.extend(core::iter::once((0, 0)).chain(memory).map(|(base, size)| DeviceClaim {
        phys_base: PhysAddr::new(base),
        size: size as usize,
        owner_pid: KERNEL,
        generation: 0,
        bdf: Some(bdf),
    }));
}

pub fn revoke_claims_for_pid(pid: u32) {
    super::pci_cfg::set_interrupt_line_for_pid(pid, false);
    let _irq = irqs_off();
    let mut claims = DEVICE_CLAIMS.write();
    claims.retain(|c| c.owner_pid.0 != pid);
}

pub fn is_owner(pid: u32) -> bool {
    DEVICE_CLAIMS.read().iter().any(|claim| claim.owner_pid.0 == pid)
}

pub fn bdf_of_pid(pid: u32) -> Option<PciBdf> {
    let claims = DEVICE_CLAIMS.read();
    claims
        .iter()
        .find(|claim| claim.owner_pid.0 == pid)
        .and_then(|claim| claim.bdf)
}

/// A driver claims the registers of its device one range after the other.
pub fn is_first_claim(pid: u32) -> bool {
    DEVICE_CLAIMS.read().iter().filter(|claim| claim.owner_pid.0 == pid).count() == 1
}

/// Calls `each` for every PCI function of `pid`. One with several claims may come several times.
pub fn devices_of_pid(pid: u32, each: impl FnMut(PciBdf)) {
    let devices: Vec<_> = DEVICE_CLAIMS.read().iter().filter(|claim| claim.owner_pid.0 == pid).filter_map(|claim| claim.bdf).collect();
    devices.into_iter().for_each(each);
}

pub fn claim_contains(pid: u32, phys_base: PhysAddr, size: usize) -> bool {
    let Some((start, end)) = checked_range(phys_base, size) else {
        return false;
    };

    let claims = DEVICE_CLAIMS.read();
    claims.iter().any(|claim| {
        if claim.owner_pid.0 != pid {
            return false;
        }

        let claim_start = claim.phys_base.as_u64();
        let claim_end = claim_start.saturating_add(claim.size as u64);
        start >= claim_start && end <= claim_end
    })
}

// ── Legacy PS/2 i8042 Claim & I/O Port Policy Helpers ────────────────────────

#[inline]
pub fn caller_is_ps2_driver(caller_pid: u32) -> bool {
    matches!(
        crate::security::service_class_of(Pid(caller_pid)),
        crate::security::ServiceClass::Ps2Driver
    )
}

/// True if this process drives a device: nobody else has a use for memory that a card can reach.
pub fn drives_a_device(pid: u32) -> bool {
    bdf_of_pid(pid).is_some()
        // It prepares the buffers of the network cards.
        || crate::security::service_class_of(Pid(pid)) == crate::security::ServiceClass::NetworkServer
}

/// True if `pid` may be told about this interrupt: only the device that it drives. Whoever listens to
/// another line learns when its device works, and stops it by never answering.
pub fn may_listen(pid: u32, vector: u8) -> bool {
    let line = vector.wrapping_sub(crate::arch::x86_64::irq::IrqVector::VECTOR_IRQ_BASE);
    if caller_is_ps2_driver(pid) { matches!(line, 1 | 12) } else { super::pci_cfg::interrupt_line_of_pid(pid) == Some(line) }
}

#[inline]
pub fn ps2_ioport_allowed(port: u64, width: u64) -> bool {
    width == 1 && matches!(port, 0x60 | 0x64)
}

#[inline]
pub fn ps2_keyboard_vector() -> u8 {
    crate::arch::x86_64::irq::IrqVector::VECTOR_IRQ_BASE + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::PciBarInfo;

    #[test]
    fn the_disk_of_the_root_cannot_be_claimed() {
        let bdf = PciBdf { bus: 200, dev: 3, func: 1 };
        let registers = PciBarInfo { kind: 0, _pad: [0; 7], phys: 0xF_0000_0000, size: 0x4000 };
        let ports = PciBarInfo { kind: 1, _pad: [0; 7], phys: 0xC000, size: 0x40 };
        reserve_for_kernel(bdf, &[registers, ports, PciBarInfo::default()]);
        let claims = DEVICE_CLAIMS.read();
        let taken = |base, size, bdf| is_taken(&claims, PhysAddr::new(base), size, bdf, Pid(42));
        // By its address, by a piece of its registers without telling whose they are, or both.
        assert!(taken(0xE_0000_0000, 0x1000, Some(bdf)));
        assert!(taken(0xF_0000_0000, 0x4000, None));
        assert!(taken(0xE_FFFF_F000, 0x1001, None));
        assert!(taken(0xF_0000_3FFF, 1, Some(PciBdf { bus: 0, dev: 0, func: 0 })));
        // The neighbours are free.
        assert!(!taken(0xF_0000_4000, 0x1000, None));
        assert!(!taken(0xE_FFFF_F000, 0x1000, Some(PciBdf { bus: 200, dev: 3, func: 0 })));
        // I/O port numbers are not memory.
        assert!(!taken(0xC000, 0x40, None));
        assert!(!taken(0, 0x1000, None));
    }
}

//! Ports, registers and memory that a device and its driver share.

use super::super::common::*;
use crate::memory::core::PhysAddr;
use crate::memory::dma::core::types::{IommuDomainId, IovaAddr};
use crate::syscall::numbers::*;
use crate::syscall::validation::write_user_typed;

use crate::drivers::device_claims::{caller_is_ps2_driver, drives_a_device, ps2_ioport_allowed};
use super::arguments::{
    dma_error_to_errno, mmio_error_to_errno, parse_dma_direction, sanitize_user_dma_map_flags,
};
use super::policy::{
    NET_DMA_PASSTHROUGH_WARNED, NetDmaPolicy, is_network_dma_caller, network_dma_hw_isolated,
    network_dma_policy, vtd_hardware_present,
};

/// ABI GI-03: `sys_ioport_read(port, width)`.
///
/// Terminal transition v0.2.0: only Ring1 driver `ps2_driver` may access
/// i8042 keyboard ports (0x60/0x64), in bytes.
pub fn sys_ioport_read(port: u64, width: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_IOPORT_READ);

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 || !caller_is_ps2_driver(caller_pid) {
        return EACCES;
    }
    if !ps2_ioport_allowed(port, width) {
        return EINVAL;
    }

    unsafe { crate::arch::x86_64::inb(port as u16) as i64 }
}

/// ABI GI-03 : `sys_ioport_write(port, value, width)`.
pub fn sys_ioport_write(port: u64, value: u64, width: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_IOPORT_WRITE);

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 || !caller_is_ps2_driver(caller_pid) {
        return EACCES;
    }
    if !ps2_ioport_allowed(port, width) || value > u8::MAX as u64 {
        return EINVAL;
    }

    unsafe {
        crate::arch::x86_64::outb(port as u16, value as u8);
    }
    0
}

/// ABI GI-03: `sys_mmio_map(phys_addr, size)` for calling PID.
pub fn sys_mmio_map(phys_addr: u64, size: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MMIO_MAP);

    if size == 0 || size > usize::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_mmio_map_for_pid(caller_pid, PhysAddr::new(phys_addr), size as usize)
    {
        Ok(virt) => virt as i64,
        Err(err) => mmio_error_to_errno(err),
    }
}

/// ABI GI-03: `sys_mmio_unmap(virt_addr, size)` for calling PID.
pub fn sys_mmio_unmap(virt_addr: u64, size: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MMIO_UNMAP);

    if size == 0 || size > usize::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_mmio_unmap_for_pid(caller_pid, virt_addr, size as usize) {
        Ok(()) => 0,
        Err(err) => mmio_error_to_errno(err),
    }
}

/// Canonical ABI GI-03:
/// `sys_dma_alloc(size, direction) -> (virt, iova)`.
/// Kernel register implementation:
/// - `rax` returns IOVA
/// - `arg3` (`user_virt_out`) receives CPU virtual address if non-null
/// - `arg4`/`arg5` remain compatibility extensions (`map_flags`, `domain_hint`)
pub fn sys_dma_alloc(
    size: u64,
    direction: u64,
    user_virt_out: u64,
    map_flags: u64,
    domain_hint: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_DMA_ALLOC);

    if size == 0 || size > usize::MAX as u64 || domain_hint > u32::MAX as u64 {
        return EINVAL;
    }

    let direction = match parse_dma_direction(direction) {
        Some(v) => v,
        None => return EINVAL,
    };

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }
    if !drives_a_device(caller_pid) {
        return EPERM;
    }

    let requested_domain = IommuDomainId(domain_hint as u32);
    let effective_domain = match crate::drivers::iommu::ensure_domain_for_pid(caller_pid) {
        Ok(domain) => domain,
        Err(_) if requested_domain.0 != 0 => requested_domain,
        Err(_) => return EAGAIN,
    };

    let net_policy = network_dma_policy(
        is_network_dma_caller(caller_pid),
        network_dma_hw_isolated(effective_domain),
        vtd_hardware_present(),
        cfg!(feature = "strict_net_dma"),
    );
    match net_policy {
        NetDmaPolicy::Denied => return EPERM,
        NetDmaPolicy::PassthroughTolerated => {
            if !NET_DMA_PASSTHROUGH_WARNED.swap(true, core::sync::atomic::Ordering::AcqRel) {
                log::warn!(
                    "net DMA without VT-d isolation (pid {}): NIC buffers are not \
                     protected by an IOMMU; build with strict_net_dma to refuse",
                    caller_pid
                );
            }
        }
        NetDmaPolicy::NotNetwork | NetDmaPolicy::Isolated => {}
    }

    match crate::drivers::sys_dma_alloc_for_pid(
        caller_pid,
        size as usize,
        direction,
        sanitize_user_dma_map_flags(map_flags),
        effective_domain,
    ) {
        Ok((virt, iova)) => {
            if user_virt_out != 0 {
                if let Err(e) = write_user_typed::<u64>(user_virt_out, virt) {
                    let _ =
                        crate::drivers::sys_dma_free_for_pid(caller_pid, iova, effective_domain);
                    return e.to_errno();
                }
            }
            iova.0 as i64
        }
        Err(err) => dma_error_to_errno(err),
    }
}

/// Canonical ABI GI-03:
/// `sys_dma_free(iova, size)`.
/// `arg3` remains a domain hint for kernel until userland layer is finalized.
pub fn sys_dma_free(iova: u64, size: u64, domain_hint: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_DMA_FREE);

    if size == 0 || size > usize::MAX as u64 || domain_hint > u32::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    if crate::drivers::dma::dma_alloc_size_for_pid(caller_pid, IovaAddr(iova))
        != Some(size as usize)
    {
        return EINVAL;
    }

    let requested_domain = IommuDomainId(domain_hint as u32);
    let effective_domain =
        crate::drivers::iommu::domain_of_pid(caller_pid).unwrap_or(requested_domain);

    match crate::drivers::sys_dma_free_for_pid(caller_pid, IovaAddr(iova), effective_domain) {
        Ok(()) => 0,
        Err(err) => dma_error_to_errno(err),
    }
}

/// Canonical ABI GI-03 : `sys_dma_sync(iova, size, direction)`.
pub fn sys_dma_sync(iova: u64, size: u64, direction: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_DMA_SYNC);

    if size == 0 || size > usize::MAX as u64 {
        return EINVAL;
    }

    let direction = match parse_dma_direction(direction) {
        Some(v) => v,
        None => return EINVAL,
    };

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_dma_sync_for_pid(caller_pid, IovaAddr(iova), size as usize, direction)
    {
        Ok(()) => 0,
        Err(err) => dma_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_dma_map(vaddr, size, direction)`.
pub fn sys_dma_map(vaddr: u64, size: u64, direction: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_DMA_MAP);

    if size == 0 || size > usize::MAX as u64 || vaddr > usize::MAX as u64 {
        return EINVAL;
    }

    let direction = match parse_dma_direction(direction) {
        Some(v) => v,
        None => return EINVAL,
    };

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }
    if !drives_a_device(caller_pid) {
        return EPERM;
    }

    match crate::drivers::sys_dma_map(caller_pid, vaddr as usize, size as usize, direction) {
        Ok(iova) => iova.0 as i64,
        Err(err) => dma_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_dma_unmap(domain_id, iova)`.
pub fn sys_dma_unmap(domain_id: u64, iova: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_DMA_UNMAP);
    if domain_id > u32::MAX as u64 {
        return EINVAL;
    }

    let requested_domain = IommuDomainId(domain_id as u32);
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let effective_domain = if caller_pid != 0 {
        crate::drivers::iommu::domain_of_pid(caller_pid).unwrap_or(requested_domain)
    } else {
        requested_domain
    };

    match crate::drivers::sys_dma_unmap(caller_pid, IovaAddr(iova), effective_domain) {
        Ok(()) => 0,
        Err(err) => dma_error_to_errno(err),
    }
}

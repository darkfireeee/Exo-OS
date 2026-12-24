//! # syscall/table/drivers.rs — Hardware driver GI-03 handlers (DMA, PCI, IRQ, MSI, MMIO)

use super::common::*;
use crate::arch::x86_64::irq::{
    irq_error_to_errno, parse_irq_source_kind, IpcEndpoint, IrqAckResult, IrqOwnerPid, IrqVector,
};
use crate::drivers::{ClaimError, MmioError, MsiError, PciCfgError, TopoError};
use crate::memory::core::PhysAddr;
use crate::memory::dma::core::types::{
    DmaDirection, DmaError, DmaMapFlags, IommuDomainId, IovaAddr,
};
use crate::process::core::pid::Pid;
use crate::syscall::numbers::*;
use crate::syscall::validation::write_user_typed;
use pci_types::PciAddress;

// ─────────────────────────────────────────────────────────────────────────────
// Handlers GI-03 Drivers (530–549)
// ─────────────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────────────
// Helpers for DMA/PCI (reusable)
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
fn parse_dma_direction(raw: u64) -> Option<DmaDirection> {
    match raw {
        DMA_TO_DEVICE => Some(DmaDirection::ToDevice),
        DMA_FROM_DEVICE => Some(DmaDirection::FromDevice),
        DMA_BOTH_WAYS => Some(DmaDirection::Bidirection),
        3 => Some(DmaDirection::None),
        _ => None,
    }
}

/// Converts the raw `map_flags` register of `sys_dma_alloc` into kernel DMA flags.
///
/// `BYPASS_IOMMU` is a kernel-internal decision (taken in `sys_dma_alloc_for_pid`
/// from the domain state) and is never accepted from Ring 1/3: a caller setting
/// bit 4 would otherwise get `IOVA == phys` with no SLPT entry, even inside a
/// `Translated` domain. The bit is silently cleared; every other flag is kept.
#[inline]
fn sanitize_user_dma_map_flags(raw: u64) -> DmaMapFlags {
    DmaMapFlags((raw as u32) & !DmaMapFlags::BYPASS_IOMMU.0)
}

/// Decision of the network DMA isolation policy for one `sys_dma_alloc` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NetDmaPolicy {
    /// Caller is neither a NIC driver nor `network_server`: policy not applicable.
    NotNetwork,
    /// Caller allocates inside the NIC domain and VT-d translates it in hardware.
    Isolated,
    /// No VT-d hardware at all: legacy passthrough is tolerated (non-strict build only).
    PassthroughTolerated,
    /// Fail-closed: the DMA would escape hardware isolation.
    Denied,
}

/// Network DMA isolation policy (network/TLS plan, phase 0).
///
/// - VT-d present but the caller's domain is not the hardware-translated NIC domain:
///   always denied. On a machine able to isolate, `sys_dma_alloc_for_pid` must never
///   fall back to `BYPASS_IOMMU` for network buffers.
/// - No VT-d hardware: denied under `strict_net_dma`, tolerated otherwise so the
///   default `make qemu` workflow (no `-device intel-iommu`) keeps its network.
#[inline]
fn network_dma_policy(
    is_network_caller: bool,
    hw_isolated: bool,
    vtd_present: bool,
    strict: bool,
) -> NetDmaPolicy {
    if !is_network_caller {
        NetDmaPolicy::NotNetwork
    } else if hw_isolated {
        NetDmaPolicy::Isolated
    } else if vtd_present || strict {
        NetDmaPolicy::Denied
    } else {
        NetDmaPolicy::PassthroughTolerated
    }
}

/// True if `pid` allocates DMA memory that a NIC will access: `network_server`
/// (NetGrant RX/TX pools) or the owner of a claimed PCI network function.
fn is_network_dma_caller(pid: u32) -> bool {
    if crate::security::service_class_of(Pid(pid)) == crate::security::ServiceClass::NetworkServer {
        return true;
    }
    crate::drivers::device_claims::bdf_of_pid(pid)
        .map(|bdf| crate::drivers::is_pci_network_bdf(bdf.bus, bdf.dev, bdf.func))
        .unwrap_or(false)
}

/// True if `domain` is the NIC domain, active, `Translated` with a real SLPT, and
/// the NIC context entry was programmed `TT_TRANSLATED` in VT-d hardware.
fn network_dma_hw_isolated(domain: IommuDomainId) -> bool {
    use crate::memory::dma::iommu::{DomainType, IOMMU_DOMAINS};

    if !crate::security::exoseal::nic_hardware_translated() {
        return false;
    }
    if crate::security::exoseal::active_nic_domain_id() != Some(domain) {
        return false;
    }
    IOMMU_DOMAINS
        .with_domain(domain, |d| {
            d.is_active()
                && d.domain_type == DomainType::Translated
                && d.page_table_phys().is_some()
        })
        .unwrap_or(false)
}

#[inline]
fn vtd_hardware_present() -> bool {
    let vtd = &crate::memory::dma::iommu::intel_vtd::INTEL_VTD;
    vtd.is_initialized() && vtd.unit_count() > 0
}

static NET_DMA_PASSTHROUGH_WARNED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[inline]
fn parse_irq_ack_result(raw: u64) -> Option<IrqAckResult> {
    match raw {
        0 => Some(IrqAckResult::Handled),
        1 => Some(IrqAckResult::NotMine),
        _ => None,
    }
}

/// Where the interrupts of a driver go: a registered endpoint that it owns, such as 21, or one
/// of its private channels, given in the high half.
fn irq_endpoint(asked: u64, caller_pid: u32) -> Result<IpcEndpoint, i64> {
    let (low, high) = (asked as u32, (asked >> 32) as u32);
    let well_known = high == 0 && low != 0;
    if well_known && super::ipc::endpoint_owner_pid(asked) != Some(caller_pid) {
        return Err(EACCES);
    }
    Ok(IpcEndpoint {
        pid: caller_pid,
        chan_idx: if well_known { low } else { high },
        generation: 0,
        flags: if well_known { IpcEndpoint::WELL_KNOWN } else { 0 },
    })
}

#[inline]
fn normalize_driver_irq(
    raw_irq: u64,
    source_kind: crate::arch::x86_64::irq::IrqSourceKind,
) -> Result<IrqVector, i64> {
    if raw_irq > u8::MAX as u64 {
        return Err(EINVAL);
    }
    let raw = raw_irq as u8;
    let vector = if source_kind.needs_ioapic_mask() && raw < IrqVector::VECTOR_IRQ_BASE {
        raw.saturating_add(IrqVector::VECTOR_IRQ_BASE)
    } else {
        raw
    };
    let vector = IrqVector(vector);
    if vector.is_valid() {
        Ok(vector)
    } else {
        Err(EINVAL)
    }
}

use crate::drivers::device_claims::{
    caller_is_ps2_driver, drives_a_device, may_listen, ps2_ioport_allowed, ps2_keyboard_vector,
};

/// Simplified ABI 32-bit BDF encode/decode:
/// - bits 31..16 : segment
/// - bits 15..8  : bus
/// - bits 7..3   : device
/// - bits 2..0   : function
#[inline]
fn parse_pci_address(raw: u64) -> PciAddress {
    let v = raw as u32;
    let segment = (v >> 16) as u16;
    let bus = ((v >> 8) & 0xFF) as u8;
    let device = ((v >> 3) & 0x1F) as u8;
    let function = (v & 0x07) as u8;
    PciAddress::new(segment, bus, device, function)
}

#[inline]
fn dma_error_to_errno(err: DmaError) -> i64 {
    match err {
        DmaError::OutOfMemory => ENOMEM,
        DmaError::NoChannel
        | DmaError::Timeout
        | DmaError::NotInitialized
        | DmaError::AlreadySubmitted
        | DmaError::Cancelled => EAGAIN,
        DmaError::HardwareError | DmaError::IommuFault => EFAULT,
        DmaError::InvalidParams
        | DmaError::MisalignedBuffer
        | DmaError::WrongZone
        | DmaError::NotSupported => EINVAL,
    }
}

#[inline]
fn claim_error_to_errno(err: ClaimError) -> i64 {
    match err {
        ClaimError::PermissionDenied => EACCES,
        ClaimError::AlreadyClaimed => EBUSY,
        ClaimError::NotInHardwareRegion | ClaimError::PhysIsRam => EINVAL,
        ClaimError::TableFull => ENOMEM,
    }
}

#[inline]
fn topo_error_to_errno(err: TopoError) -> i64 {
    match err {
        TopoError::TopologyTableFull => ENOMEM,
    }
}

#[inline]
fn pci_cfg_error_to_errno(err: PciCfgError) -> i64 {
    match err {
        PciCfgError::NotClaimed => EPERM,
        PciCfgError::PermissionDenied => EACCES,
        PciCfgError::InvalidParams => EINVAL,
    }
}

#[inline]
fn mmio_error_to_errno(err: MmioError) -> i64 {
    match err {
        MmioError::PermissionDenied => EACCES,
        MmioError::AlreadyMapped => EBUSY,
        MmioError::OutOfMemory => ENOMEM,
        MmioError::NotMapped => EFAULT,
        MmioError::InvalidParams => EINVAL,
    }
}

#[inline]
fn msi_error_to_errno(err: MsiError) -> i64 {
    match err {
        MsiError::NotFound => ENOENT,
        MsiError::TableFull | MsiError::NoSpace => ENOMEM,
        MsiError::AmbiguousClaim => EINVAL,
        MsiError::InvalidParams => EINVAL,
    }
}

/// Canonical GI-03 ABI.
/// Kernel register encoding:
/// `sys_irq_register(irq, endpoint_lo, endpoint_hi, source_kind, bdf_raw, has_bdf)`.
/// `endpoint_lo = pid | (chan_idx << 32)`, `endpoint_hi = generation | (_pad << 32)`.
pub fn sys_irq_register(
    irq: u64,
    endpoint: u64,
    _reserved: u64,
    source_kind: u64,
    bdf_raw: u64,
    has_bdf: u64,
) -> i64 {
    stat_inc(SYS_IRQ_REGISTER);

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    let source_kind = match parse_irq_source_kind(source_kind) {
        Some(kind) => kind,
        None => return EINVAL,
    };
    let vector = match normalize_driver_irq(irq, source_kind) {
        Ok(vector) => vector,
        Err(errno) => return errno,
    };

    if !may_listen(caller_pid, vector.as_u8()) {
        return EPERM;
    }

    let endpoint = match irq_endpoint(endpoint, caller_pid) {
        Ok(endpoint) => endpoint,
        Err(errno) => return errno,
    };

    let bdf = if has_bdf != 0 { Some(bdf_raw) } else { None };

    match crate::arch::x86_64::irq::sys_irq_register(vector, endpoint, source_kind, bdf) {
        Ok(reg_id) => {
            crate::drivers::set_interrupt_line_for_pid(caller_pid, true);
            if vector.as_u8() == ps2_keyboard_vector() && caller_is_ps2_driver(caller_pid) {
                crate::arch::x86_64::terminal::handoff_keyboard_to_ring1();
                // Promote PS/2 hardware IRQ driver to interactive RT RoundRobin so
                // 16-byte controller FIFOs never overflow behind heavy CFS/GUI draws.
                let tcb_ptr = crate::scheduler::core::switch::current_thread_raw();
                if !tcb_ptr.is_null() {
                    let _irq = crate::scheduler::core::preempt::IrqGuard::new();
                    // SAFETY: `tcb_ptr` is the currently executing thread (`!is_queued()`).
                    let tcb = unsafe { &mut *tcb_ptr };
                    if !tcb.is_queued() {
                        tcb.policy = crate::scheduler::core::task::SchedPolicy::RoundRobin;
                        tcb.priority = crate::scheduler::core::task::Priority(40);
                    }
                }
            }
            reg_id as i64
        }
        Err(err) => irq_error_to_errno(err),
    }
}

/// Canonical GI-03 ABI:
/// `sys_irq_ack(irq, reg_id, reserved, wave_gen, result)`.
pub fn sys_irq_ack(
    irq: u64,
    reg_id: u64,
    _reserved: u64,
    wave_gen: u64,
    result_raw: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_IRQ_ACK);
    if irq > u8::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    let vector = IrqVector(irq as u8);
    if !vector.is_valid() {
        return EINVAL;
    }

    let result = match parse_irq_ack_result(result_raw) {
        Some(result) => result,
        None => return EINVAL,
    };

    match crate::arch::x86_64::irq::ack_irq(
        vector,
        reg_id,
        IrqOwnerPid(caller_pid),
        wave_gen,
        result,
    ) {
        Ok(()) => 0,
        Err(err) => irq_error_to_errno(err),
    }
}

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

/// ABI GI-03: `sys_pci_cfg_read(offset)` for claimed device of calling PID.
pub fn sys_pci_cfg_read(offset: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PCI_CFG_READ);

    if offset > u16::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_pci_cfg_read_for_pid(caller_pid, offset as u16) {
        Ok(value) => value as i64,
        Err(err) => pci_cfg_error_to_errno(err),
    }
}

/// ABI GI-03: `sys_pci_cfg_write(offset, value)` for claimed device of calling PID.
pub fn sys_pci_cfg_write(offset: u64, value: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PCI_CFG_WRITE);

    if offset > u16::MAX as u64 || value > u32::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_pci_cfg_write_for_pid(caller_pid, offset as u16, value as u32) {
        Ok(()) => 0,
        Err(err) => pci_cfg_error_to_errno(err),
    }
}

/// ABI GI-03: `sys_pci_bus_master(enable)` for claimed device of calling PID.
pub fn sys_pci_bus_master(enable: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PCI_BUS_MASTER);

    if enable > 1 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_pci_bus_master_for_pid(caller_pid, enable != 0) {
        Ok(()) => 0,
        Err(err) => pci_cfg_error_to_errno(err),
    }
}

/// Hardware driver classes authorized to own a claimed PCI/MMIO device and
/// configure bridge topology. Strictly mirrors `exo_device_server::claim_validator`.
#[inline]
fn is_pci_hardware_driver_class(class: crate::security::ServiceClass) -> bool {
    matches!(
        class,
        crate::security::ServiceClass::VirtioDriver
            | crate::security::ServiceClass::NetworkServer
            | crate::security::ServiceClass::FbServer
            | crate::security::ServiceClass::AudioServer
            | crate::security::ServiceClass::UsbServer
            | crate::security::ServiceClass::Ps2Driver
    )
}

#[inline]
fn is_pci_claim_authorized(
    caller_pid: u32,
    caller_class: crate::security::ServiceClass,
    caller_restrictions: u64,
    owner_pid: u32,
    owner_class: crate::security::ServiceClass,
    owner_restrictions: u64,
) -> Result<(), i64> {
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;

    if caller_pid == 0 {
        return Err(EACCES);
    }
    let forbidden = restriction_flags::SANDBOX_FULL | restriction_flags::NO_RING1_CRITICAL_IPC;
    if (caller_restrictions & forbidden) != 0 || (owner_restrictions & forbidden) != 0 {
        return Err(EPERM);
    }

    if owner_pid == caller_pid {
        if is_pci_hardware_driver_class(caller_class)
            || matches!(
                caller_class,
                ServiceClass::InitServer | ServiceClass::DeviceServer
            )
        {
            return Ok(());
        }
        return Err(EACCES);
    }

    // Cross-PID claim delegation is restricted strictly to the control plane
    // (`init_server` or `device_server`) targeting an authorized hardware driver.
    if matches!(
        caller_class,
        ServiceClass::InitServer | ServiceClass::DeviceServer
    ) && is_pci_hardware_driver_class(owner_class)
        && owner_pid > 2
    {
        Ok(())
    } else {
        Err(EACCES)
    }
}

#[inline]
fn is_pci_topology_authorized(
    caller_pid: u32,
    caller_class: crate::security::ServiceClass,
    caller_restrictions: u64,
    child: PciAddress,
    parent: PciAddress,
) -> Result<(), i64> {
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;

    if caller_pid == 0 {
        return Err(EACCES);
    }
    let forbidden = restriction_flags::SANDBOX_FULL | restriction_flags::NO_RING1_CRITICAL_IPC;
    if (caller_restrictions & forbidden) != 0 {
        return Err(EPERM);
    }
    if !matches!(
        caller_class,
        ServiceClass::InitServer | ServiceClass::DeviceServer | ServiceClass::ExoShield
    ) && !is_pci_hardware_driver_class(caller_class)
    {
        return Err(EACCES);
    }
    if child == parent {
        return Err(EINVAL);
    }
    Ok(())
}

/// ABI GI-03 : `sys_pci_claim(phys_addr, size, owner_pid, bdf_raw, has_bdf)`.
pub fn sys_pci_claim(
    phys_addr: u64,
    size: u64,
    owner_pid: u64,
    bdf_raw: u64,
    has_bdf: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_PCI_CLAIM);
    if phys_addr == 0
        || size == 0
        || size > usize::MAX as u64
        || phys_addr.checked_add(size).is_none()
        || owner_pid == 0
        || owner_pid > u32::MAX as u64
    {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let owner_pid = owner_pid as u32;
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    let owner_class = crate::security::service_class_of(Pid(owner_pid));
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    let owner_restrictions = crate::security::zero_trust::process_restrictions(owner_pid);
    if let Err(errno) = is_pci_claim_authorized(
        caller_pid,
        caller_class,
        caller_restrictions,
        owner_pid,
        owner_class,
        owner_restrictions,
    ) {
        return errno;
    }

    let bdf = if has_bdf != 0 {
        Some(parse_pci_address(bdf_raw))
    } else {
        None
    };

    if bdf.is_none()
        && owner_pid == caller_pid
        && caller_class == crate::security::ServiceClass::FbServer
        && crate::arch::x86_64::framebuffer_early::user_framebuffer_contains(phys_addr, size)
    {
        return match crate::drivers::device_claims::claim_trusted_mmio_for_pid(
            PhysAddr::new(phys_addr),
            size as usize,
            owner_pid,
        ) {
            Ok(()) => {
                if crate::drivers::iommu::ensure_domain_for_pid(owner_pid).is_err() {
                    let _ = crate::drivers::release_claim_for_owner(owner_pid);
                    return EAGAIN;
                }
                0
            }
            Err(err) => claim_error_to_errno(err),
        };
    }

    match crate::drivers::sys_pci_claim(
        PhysAddr::new(phys_addr),
        size as usize,
        owner_pid,
        bdf,
        caller_pid,
    ) {
        Ok(()) => {
            let bind_res = if let Some(pci_addr) = bdf {
                let device = crate::memory::dma::iommu::PciBdf::new(pci_addr.bus(), pci_addr.device(), pci_addr.function());
                if crate::drivers::is_pci_network_bdf(
                    pci_addr.bus(),
                    pci_addr.device(),
                    pci_addr.function(),
                ) {
                    if crate::drivers::device_claims::is_first_claim(owner_pid) {
                        crate::drivers::iommu::confine::silence(device);
                    }
                    crate::security::exoseal::ensure_nic_translated_domain_for_bdf(
                        pci_addr.bus(),
                        pci_addr.device(),
                        pci_addr.function(),
                    )
                    .ok_or(())
                    .and_then(|nic_dom| {
                        crate::drivers::iommu::bind_pid_to_nic_domain(owner_pid, nic_dom, true)
                    })
                } else {
                    crate::drivers::iommu::ensure_domain_for_pid(owner_pid).and_then(|domain| {
                        crate::drivers::iommu::confine::confine(device, domain).map(|()| domain).map_err(|_| ())
                    })
                }
            } else {
                crate::drivers::iommu::ensure_domain_for_pid(owner_pid)
            };
            if bind_res.is_err() {
                let _ = crate::drivers::release_claim_for_owner(owner_pid);
                return EAGAIN;
            }
            0
        }
        Err(err) => claim_error_to_errno(err),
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

/// ABI GI-03 : `sys_msi_alloc(count)`.
pub fn sys_msi_alloc(count: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MSI_ALLOC);

    if count == 0 || count > u16::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_msi_alloc_for_pid(caller_pid, count as u16) {
        Ok(handle) => handle as i64,
        Err(err) => msi_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_msi_config(handle, vector_idx)`.
pub fn sys_msi_config(handle: u64, vector_idx: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MSI_CONFIG);

    if vector_idx > u16::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_msi_config_for_pid(caller_pid, handle, vector_idx as u16) {
        Ok(_vector) => 0,
        Err(err) => msi_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_msi_free(handle)`.
pub fn sys_msi_free(handle: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_MSI_FREE);

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_msi_free_for_pid(caller_pid, handle) {
        Ok(()) => 0,
        Err(err) => msi_error_to_errno(err),
    }
}

/// Canonical GI-03 ABI: `sys_pci_set_topology(child_bdf_raw, parent_bdf_raw)`.
pub fn sys_pci_set_topology(
    bdf_raw: u64,
    parent_bdf_raw: u64,
    has_parent: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_PCI_SET_TOPOLOGY);

    if has_parent == 0 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    let address = parse_pci_address(bdf_raw);
    let parent_bridge = parse_pci_address(parent_bdf_raw);

    if let Err(errno) = is_pci_topology_authorized(
        caller_pid,
        caller_class,
        caller_restrictions,
        address,
        parent_bridge,
    ) {
        return errno;
    }

    match crate::drivers::sys_pci_set_topology(address, parent_bridge) {
        Ok(()) => 0,
        Err(err) => topo_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_pci_find_device(vendor, device, class, subclass, index, out_ptr)`.
///
/// `vendor`/`device` set to 0 mean wildcard. `class`/`subclass` set to a value
/// greater than 255 mean wildcard. The result is written into
/// `PciDeviceInfo` in userspace and contains the BDF, IRQ, and BAR0.
pub fn sys_pci_find_device(
    vendor_filter: u64,
    device_filter: u64,
    class_filter: u64,
    subclass_filter: u64,
    index: u64,
    out_ptr: u64,
) -> i64 {
    stat_inc(SYS_PCI_FIND_DEVICE);

    if vendor_filter > u16::MAX as u64
        || device_filter > u16::MAX as u64
        || class_filter > u16::MAX as u64
        || subclass_filter > u16::MAX as u64
        || index > u32::MAX as u64
        || out_ptr == 0
    {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    if (caller_restrictions
        & (crate::security::zero_trust::restriction_flags::SANDBOX_FULL
            | crate::security::zero_trust::restriction_flags::NO_RING1_CRITICAL_IPC))
        != 0
    {
        return EPERM;
    }
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    if !crate::security::ipc_policy::is_ring1_trusted_class(caller_class) {
        return EACCES;
    }

    let Some(info) = crate::drivers::find_pci_device(
        vendor_filter as u16,
        device_filter as u16,
        class_filter as u16,
        subclass_filter as u16,
        index as u32,
    ) else {
        return ENOENT;
    };

    match write_user_typed::<crate::drivers::PciDeviceInfo>(out_ptr, info) {
        Ok(()) => 0,
        Err(err) => err.to_errno(),
    }
}

pub use exo_wire::display::FramebufferInfoWire;

/// `framebuffer_info(out)` -> boot framebuffer info for Ring1 fb_server.
/// SYS_FRAMEBUFFER_INFO — exposed only to trusted Ring1 processes.
///
/// SECURITY: This syscall returns the physical address of the framebuffer.
/// Only the first caller (fb_server) is authorized; any other PID
/// receives EACCES. The authorization is stored in FB_INFO_AUTHORIZED_PID.
static FB_INFO_AUTHORIZED_PID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

#[inline]
fn is_framebuffer_info_authorized(
    caller_pid: u32,
    caller_class: crate::security::ServiceClass,
    caller_restrictions: u64,
    is_init_root_child: bool,
    pcb_name: &[u8],
) -> Result<(), i64> {
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;

    if caller_pid == 0 {
        return Err(EACCES);
    }
    let forbidden = restriction_flags::SANDBOX_FULL | restriction_flags::NO_RING1_CRITICAL_IPC;
    if (caller_restrictions & forbidden) != 0 {
        return Err(EPERM);
    }
    if matches!(
        caller_class,
        ServiceClass::FbServer | ServiceClass::InitServer
    ) {
        return Ok(());
    }
    if is_init_root_child {
        let len = pcb_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(pcb_name.len());
        let n = &pcb_name[..len];
        if n.starts_with(b"fb_server")
            || n.starts_with(b"fb-server")
            || n.starts_with(b"exo-fb-server")
            || n.starts_with(b"exo_fb_server")
        {
            return Ok(());
        }
    }
    Err(EACCES)
}

pub fn sys_framebuffer_info(out_ptr: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use core::sync::atomic::Ordering;
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    let (is_init_root_child, name_snap) = crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(Pid(caller_pid))
        .map(|pcb| {
            (
                pcb.ppid().0 <= 1 && pcb.creds.lock().euid == 0,
                pcb.name_snapshot(),
            )
        })
        .unwrap_or((false, [0u8; crate::process::core::pcb::PROCESS_NAME_LEN]));
    if let Err(errno) = is_framebuffer_info_authorized(
        caller_pid,
        caller_class,
        caller_restrictions,
        is_init_root_child,
        &name_snap,
    ) {
        return errno;
    }
    // Authorize only the live fb_server; allow a restarted server to reclaim if the old owner died.
    loop {
        let authorized = FB_INFO_AUTHORIZED_PID.load(Ordering::Acquire);
        if authorized == caller_pid {
            break;
        }
        let can_claim = authorized == 0
            || crate::process::core::registry::PROCESS_REGISTRY
                .find_by_pid(Pid(authorized))
                .map(|pcb| {
                    matches!(
                        pcb.state(),
                        crate::process::core::pcb::ProcessState::Zombie
                            | crate::process::core::pcb::ProcessState::Dead
                    ) || pcb.is_exiting()
                })
                .unwrap_or(true);
        if !can_claim {
            return EACCES;
        }
        if FB_INFO_AUTHORIZED_PID
            .compare_exchange(authorized, caller_pid, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            break;
        }
    }
    stat_inc(SYS_FRAMEBUFFER_INFO);
    if out_ptr == 0 {
        return EFAULT;
    }
    let Some((phys_addr, width, height, stride_pixels, bpp, format, size_bytes)) =
        crate::arch::x86_64::framebuffer_early::user_framebuffer_info()
    else {
        return ENOENT;
    };
    crate::arch::x86_64::framebuffer_early::deactivate_for_userspace();
    if size_bytes == 0 || size_bytes > usize::MAX as u64 {
        return EINVAL;
    }

    if let Err(err) = crate::drivers::device_claims::claim_trusted_mmio_for_pid(
        PhysAddr::new(phys_addr),
        size_bytes as usize,
        caller_pid,
    ) {
        return claim_error_to_errno(err);
    }

    let info = FramebufferInfoWire {
        phys_addr,
        width,
        height,
        stride_pixels,
        bpp,
        format,
        _pad: 0,
        size_bytes,
    };
    match write_user_typed(out_ptr, info) {
        Ok(()) => 0,
        Err(_) => EFAULT,
    }
}

#[cfg(test)]
mod gi03_alignment_tests {
    use super::*;
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;

    #[test]
    fn network_dma_policy_is_fail_closed() {
        use NetDmaPolicy::*;
        // Non-network callers are out of scope whatever the IOMMU state.
        for (iso, vtd, strict) in [
            (false, false, false),
            (false, true, true),
            (true, true, false),
        ] {
            assert_eq!(network_dma_policy(false, iso, vtd, strict), NotNetwork);
        }
        // Hardware-translated NIC domain: allowed in every build.
        assert_eq!(network_dma_policy(true, true, true, false), Isolated);
        assert_eq!(network_dma_policy(true, true, true, true), Isolated);
        // VT-d present but domain not hardware-translated: denied, strict or not.
        assert_eq!(network_dma_policy(true, false, true, false), Denied);
        assert_eq!(network_dma_policy(true, false, true, true), Denied);
        // No VT-d at all: denied only in strict builds.
        assert_eq!(network_dma_policy(true, false, false, true), Denied);
        assert_eq!(
            network_dma_policy(true, false, false, false),
            PassthroughTolerated
        );
    }

    #[test]
    fn dma_alloc_user_flags_never_carry_bypass_iommu() {
        // Bit 4 alone is stripped.
        assert_eq!(sanitize_user_dma_map_flags(1 << 4).0, 0);
        // Every bit set: only BYPASS_IOMMU disappears.
        let all = sanitize_user_dma_map_flags(u32::MAX as u64);
        assert!(!all.contains(DmaMapFlags::BYPASS_IOMMU));
        assert_eq!(all.0, u32::MAX & !DmaMapFlags::BYPASS_IOMMU.0);
        // Legitimate flags are preserved untouched.
        let legit = DmaMapFlags::DMA32.0 | DmaMapFlags::CONTIGUOUS.0 | DmaMapFlags::CACHE_SYNC.0;
        assert_eq!(
            sanitize_user_dma_map_flags((legit | DmaMapFlags::BYPASS_IOMMU.0) as u64).0,
            legit
        );
        // Today's callers (virtio_net virtqueue.rs, network_server buf_pool.rs) pass 0.
        assert_eq!(sanitize_user_dma_map_flags(0).0, 0);
    }

    #[test]
    fn pci_claim_alignment_allows_control_plane_and_driver_self_claims() {
        // Control plane (`device_server` / `init_server`) delegating to real hardware drivers.
        for driver_class in [
            ServiceClass::VirtioDriver,
            ServiceClass::NetworkServer,
            ServiceClass::FbServer,
            ServiceClass::AudioServer,
            ServiceClass::UsbServer,
            ServiceClass::Ps2Driver,
        ] {
            assert_eq!(
                is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 20, driver_class, 0),
                Ok(())
            );
            assert_eq!(
                is_pci_claim_authorized(1, ServiceClass::InitServer, 0, 20, driver_class, 0),
                Ok(())
            );
            // Driver self-claim (`owner_pid == caller_pid`).
            assert_eq!(
                is_pci_claim_authorized(20, driver_class, 0, 20, driver_class, 0),
                Ok(())
            );
        }
    }

    #[test]
    fn pci_claim_alignment_blocks_unprivileged_delegation_and_confinement() {
        // Non-driver classes cannot self-claim or receive delegated claims.
        for denied_class in [
            ServiceClass::Unknown,
            ServiceClass::Exosh,
            ServiceClass::ExoCompositor,
            ServiceClass::SchedulerServer,
            ServiceClass::VfsServer,
            ServiceClass::MemoryServer,
            ServiceClass::CryptoServer,
        ] {
            assert_eq!(
                is_pci_claim_authorized(40, denied_class, 0, 40, denied_class, 0),
                Err(EACCES)
            );
            assert_eq!(
                is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 40, denied_class, 0),
                Err(EACCES)
            );
        }

        // Drivers cannot claim on behalf of another PID.
        assert_eq!(
            is_pci_claim_authorized(
                20,
                ServiceClass::VirtioDriver,
                0,
                21,
                ServiceClass::VirtioDriver,
                0
            ),
            Err(EACCES)
        );

        // Infrastructure PIDs 1 and 2 cannot be delegated PCI ownership.
        assert_eq!(
            is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 1, ServiceClass::VirtioDriver, 0),
            Err(EACCES)
        );
        assert_eq!(
            is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 2, ServiceClass::VirtioDriver, 0),
            Err(EACCES)
        );

        // Confined caller or target is rejected with EPERM.
        assert_eq!(
            is_pci_claim_authorized(
                20,
                ServiceClass::VirtioDriver,
                restriction_flags::SANDBOX_FULL,
                20,
                ServiceClass::VirtioDriver,
                0
            ),
            Err(EPERM)
        );
        assert_eq!(
            is_pci_claim_authorized(
                6,
                ServiceClass::DeviceServer,
                0,
                20,
                ServiceClass::VirtioDriver,
                restriction_flags::NO_RING1_CRITICAL_IPC
            ),
            Err(EPERM)
        );
    }

    #[test]
    fn pci_topology_alignment_allows_audio_usb_and_rejects_self_loop() {
        let dev = PciAddress::new(0, 0, 3, 0);
        let root = PciAddress::new(0, 0, 0, 0);

        for allowed in [
            ServiceClass::InitServer,
            ServiceClass::DeviceServer,
            ServiceClass::ExoShield,
            ServiceClass::VirtioDriver,
            ServiceClass::AudioServer,
            ServiceClass::UsbServer,
            ServiceClass::NetworkServer,
            ServiceClass::FbServer,
        ] {
            assert_eq!(is_pci_topology_authorized(10, allowed, 0, dev, root), Ok(()));
        }

        // Self-loop bridge rejected.
        assert_eq!(
            is_pci_topology_authorized(6, ServiceClass::DeviceServer, 0, dev, dev),
            Err(EINVAL)
        );
        // Unprivileged or confined callers rejected.
        assert_eq!(
            is_pci_topology_authorized(40, ServiceClass::Exosh, 0, dev, root),
            Err(EACCES)
        );
        assert_eq!(
            is_pci_topology_authorized(
                10,
                ServiceClass::AudioServer,
                restriction_flags::SANDBOX_FULL,
                dev,
                root
            ),
            Err(EPERM)
        );
    }

    #[test]
    fn framebuffer_info_alignment_restricts_pre_register_callers_to_fb_server_binary() {
        // Registered FbServer and InitServer are authorized.
        assert_eq!(
            is_framebuffer_info_authorized(13, ServiceClass::FbServer, 0, false, b""),
            Ok(())
        );
        assert_eq!(
            is_framebuffer_info_authorized(1, ServiceClass::InitServer, 0, false, b""),
            Ok(())
        );
        // Pre-registration boot path: only direct init root child named fb_server / exo-fb-server.
        assert_eq!(
            is_framebuffer_info_authorized(13, ServiceClass::Unknown, 0, true, b"exo-fb-server\0"),
            Ok(())
        );
        assert_eq!(
            is_framebuffer_info_authorized(13, ServiceClass::Unknown, 0, true, b"fb_server\0"),
            Ok(())
        );
        // Other root children of init (e.g. exosh, audio_server, rogue helper) MUST NOT steal FB_INFO!
        assert_eq!(
            is_framebuffer_info_authorized(14, ServiceClass::Unknown, 0, true, b"exosh\0"),
            Err(EACCES)
        );
        assert_eq!(
            is_framebuffer_info_authorized(16, ServiceClass::AudioServer, 0, true, b"audio_server\0"),
            Err(EACCES)
        );
        // Confined callers rejected with EPERM even if FbServer.
        assert_eq!(
            is_framebuffer_info_authorized(
                13,
                ServiceClass::FbServer,
                restriction_flags::SANDBOX_FULL,
                true,
                b"fb_server\0"
            ),
            Err(EPERM)
        );
    }
}


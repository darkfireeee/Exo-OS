//! What drivers give, and the errors that they get.

use crate::arch::x86_64::irq::{IpcEndpoint, IrqAckResult, IrqVector};
use crate::drivers::{ClaimError, MmioError, MsiError, PciCfgError, TopoError};
use crate::memory::dma::core::types::{DmaDirection, DmaError, DmaMapFlags};
use crate::syscall::numbers::*;
use pci_types::PciAddress;

// ─────────────────────────────────────────────────────────────────────────────
// Helpers for DMA/PCI (reusable)
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
pub(super) fn parse_dma_direction(raw: u64) -> Option<DmaDirection> {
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
pub(super) fn sanitize_user_dma_map_flags(raw: u64) -> DmaMapFlags {
    DmaMapFlags((raw as u32) & !DmaMapFlags::BYPASS_IOMMU.0)
}

#[inline]
pub(super) fn parse_irq_ack_result(raw: u64) -> Option<IrqAckResult> {
    match raw {
        0 => Some(IrqAckResult::Handled),
        1 => Some(IrqAckResult::NotMine),
        _ => None,
    }
}

/// Where the interrupts of a driver go: a registered endpoint that it owns, such as 21, or one
/// of its private channels, given in the high half.
pub(super) fn irq_endpoint(asked: u64, caller_pid: u32) -> Result<IpcEndpoint, i64> {
    let (low, high) = (asked as u32, (asked >> 32) as u32);
    let well_known = high == 0 && low != 0;
    if well_known && super::super::ipc::endpoint_owner_pid(asked) != Some(caller_pid) {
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
pub(super) fn normalize_driver_irq(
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

/// Simplified ABI 32-bit BDF encode/decode:
/// - bits 31..16 : segment
/// - bits 15..8  : bus
/// - bits 7..3   : device
/// - bits 2..0   : function
#[inline]
pub(super) fn parse_pci_address(raw: u64) -> PciAddress {
    let v = raw as u32;
    let segment = (v >> 16) as u16;
    let bus = ((v >> 8) & 0xFF) as u8;
    let device = ((v >> 3) & 0x1F) as u8;
    let function = (v & 0x07) as u8;
    PciAddress::new(segment, bus, device, function)
}

#[inline]
pub(super) fn dma_error_to_errno(err: DmaError) -> i64 {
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
pub(super) fn claim_error_to_errno(err: ClaimError) -> i64 {
    match err {
        ClaimError::PermissionDenied => EACCES,
        ClaimError::AlreadyClaimed => EBUSY,
        ClaimError::NotInHardwareRegion | ClaimError::PhysIsRam => EINVAL,
        ClaimError::TableFull => ENOMEM,
    }
}

#[inline]
pub(super) fn topo_error_to_errno(err: TopoError) -> i64 {
    match err {
        TopoError::TopologyTableFull => ENOMEM,
    }
}

#[inline]
pub(super) fn pci_cfg_error_to_errno(err: PciCfgError) -> i64 {
    match err {
        PciCfgError::NotClaimed => EPERM,
        PciCfgError::PermissionDenied => EACCES,
        PciCfgError::InvalidParams => EINVAL,
    }
}

#[inline]
pub(super) fn mmio_error_to_errno(err: MmioError) -> i64 {
    match err {
        MmioError::PermissionDenied => EACCES,
        MmioError::AlreadyMapped => EBUSY,
        MmioError::OutOfMemory => ENOMEM,
        MmioError::NotMapped => EFAULT,
        MmioError::InvalidParams => EINVAL,
    }
}

#[inline]
pub(super) fn msi_error_to_errno(err: MsiError) -> i64 {
    match err {
        MsiError::NotFound => ENOENT,
        MsiError::TableFull | MsiError::NoSpace => ENOMEM,
        MsiError::AmbiguousClaim => EINVAL,
        MsiError::InvalidParams => EINVAL,
    }
}

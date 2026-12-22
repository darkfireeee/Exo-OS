//! Claim authorization validator for `device_server`.
//!
//! Enforces the same hardware driver `ServiceClass` allowlist and Zero-Trust
//! confinement rules enforced in Ring 0 (`kernel/src/syscall/table/drivers.rs`).

use exo_syscall_abi as syscall;

use crate::protocol::{DEVICE_CLAIM_FLAG_HAS_BDF, DEVICE_CLAIM_VALID_FLAGS};
use crate::registry::PciRegistry;

/// Kernel-attested Ring 1 hardware driver classes allowed to own a claimed PCI device.
///
/// Infrastructure/control-plane services (`InitServer`, `IpcBroker`, `DeviceServer`,
/// `SchedulerServer`, `ExoShield`, `MemoryServer`, `VfsServer`, `CryptoServer`) and
/// Stratum 2 / Ring 3 processes (`Exosh`, `ExoCompositor`, `Unknown`) are strictly excluded.
pub const DEVICE_CLAIM_ALLOWED_CLASSES: &[u8] = &[
    syscall::SVC_VIRTIO_DRIVER,
    syscall::SVC_NETWORK_SERVER,
    syscall::SVC_FB_SERVER,
    syscall::SVC_AUDIO_SERVER,
    syscall::SVC_USB_SERVER,
    syscall::SVC_PS2_DRIVER,
];

#[inline]
pub fn is_claim_allowed_class(class: u8) -> bool {
    DEVICE_CLAIM_ALLOWED_CLASSES.contains(&class)
}

/// Input bundle for validating a PCI claim request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimValidationInput {
    pub phys_base: u64,
    pub size: u64,
    pub owner_pid: u32,
    pub owner_class: u8,
    pub owner_restrictions: u32,
    pub self_pid: u32,
    pub bdf_raw: u32,
    pub flags: u32,
}

/// Pure, deterministic claim validator (used directly by `DeviceService` and host tests).
///
/// Checks caller-independent authorization before consulting the registry so
/// unauthorized targets cannot probe which PCI BDFs exist.
pub fn validate_claim_with(
    registry: &PciRegistry,
    input: &ClaimValidationInput,
) -> Result<(), i64> {
    if input.phys_base == 0
        || input.size == 0
        || input.phys_base.checked_add(input.size).is_none()
        || input.owner_pid == 0
    {
        return Err(syscall::EINVAL);
    }

    // Never allow core infrastructure PIDs (init, ipc_router, device_server) as PCI owners.
    if input.owner_pid <= 2 || (input.self_pid != 0 && input.owner_pid == input.self_pid) {
        return Err(syscall::EPERM);
    }

    // Reject quarantined or critical-IPC-restricted targets.
    let forbidden = syscall::EXO_RESTRICT_SANDBOX_FULL | syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC;
    if (input.owner_restrictions & forbidden) != 0 {
        return Err(syscall::EPERM);
    }

    if !is_claim_allowed_class(input.owner_class) {
        return Err(syscall::EPERM);
    }

    if (input.flags & !DEVICE_CLAIM_VALID_FLAGS) != 0
        || (input.flags & DEVICE_CLAIM_FLAG_HAS_BDF) == 0
    {
        return Err(syscall::EINVAL);
    }

    let snapshot = registry
        .snapshot_by_bdf(input.bdf_raw)
        .ok_or(syscall::ENOENT)?;

    if snapshot.phys_base != input.phys_base || snapshot.size != input.size {
        return Err(syscall::EINVAL);
    }

    if snapshot.owner_pid != 0 {
        return Err(syscall::EBUSY);
    }

    Ok(())
}

/// Convenience wrapper querying live kernel peer metadata via `exo_syscall_abi`.
pub fn validate_claim(
    registry: &PciRegistry,
    phys_base: u64,
    size: u64,
    owner_pid: u32,
    self_pid: u32,
    bdf_raw: u32,
    flags: u32,
) -> Result<(), i64> {
    let input = ClaimValidationInput {
        phys_base,
        size,
        owner_pid,
        owner_class: syscall::peer_service_class(owner_pid),
        owner_restrictions: syscall::peer_restrictions(owner_pid),
        self_pid,
        bdf_raw,
        flags,
    };
    validate_claim_with(registry, &input)
}

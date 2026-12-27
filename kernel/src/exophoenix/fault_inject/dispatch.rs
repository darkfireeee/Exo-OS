//! Who may ask for a fault, and which one.

use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::syscall::errno::{EFAULT, EINVAL, EPERM};
use crate::syscall::validation::{copy_from_user, copy_to_user, check_user_buffer};

use super::dma::phoenix_inject_dma_iommu_stress;
use super::kernel::{
    phoenix_inject_exofs_crash_mid_epoch, phoenix_inject_kernel_a_deadlock,
    phoenix_inject_kernel_a_panic, phoenix_inject_kernel_a_text_corrupt,
    phoenix_inject_strate1_cold_kill,
};
use super::stall::phoenix_inject_ap_stall_freeze;
use super::stress::{
    phoenix_inject_crypto_aead_nonce_verify, phoenix_inject_exoveil_and_p0_stress,
    phoenix_inject_irq_storm_and_masked_since,
};

pub const SUBCMD_MINT_FAULT_CAP: u64 = 9;
pub const FAULT_KERNEL_A_PANIC: u64 = 10;
pub const FAULT_KERNEL_A_DEADLOCK: u64 = 11;
pub const FAULT_KERNEL_A_TEXT_CORRUPT: u64 = 12;
pub const FAULT_AP_STALL_FREEZE: u64 = 13;
pub const FAULT_STRATE1_COLD_KILL: u64 = 14;
pub const FAULT_EXOFS_CRASH_MID_EPOCH: u64 = 15;
pub const FAULT_IRQ_STORM_AND_MASKED_SINCE: u64 = 16;
pub const FAULT_EXOVEIL_AND_P0_STRESS: u64 = 17;
pub const FAULT_DMA_IOMMU_STRESS: u64 = 18;
pub const FAULT_CRYPTO_AEAD_NONCE_VERIFY: u64 = 19;

/// Snapshot returned by `FAULT_EXOVEIL_AND_P0_STRESS(arg1 = 1)` for `F9` 50-cycle leak accounting.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PhoenixLeakSnapshot {
    pub free_frames: u64,
    pub active_pids: u64,
    pub p0_used: u64,
    pub ledger_verified: u64,
    pub online_cpus: u64,
    pub is_kvm: u64,
    pub vtd_units: u64,
    pub heartbeat: u64,
}

fn caller_is_privileged_runner(caller_pid: u32) -> bool {
    if caller_pid <= 1 {
        return true;
    }
    let restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    if (restrictions & crate::security::zero_trust::restriction_flags::NO_RING1_CRITICAL_IPC) != 0 {
        return false;
    }
    let class = crate::security::service_class_of(Pid(caller_pid));
    if matches!(
        class,
        crate::security::ServiceClass::InitServer
            | crate::security::ServiceClass::ExoShield
            | crate::security::ServiceClass::Exosh
    ) {
        return true;
    }
    PROCESS_REGISTRY
        .find_by_pid(Pid(caller_pid))
        .map(|pcb| pcb.is_root())
        .unwrap_or(false)
}

fn verify_fault_cap_from_user(token_ptr: u64, caller_pid: u32) -> Result<(), i64> {
    if token_ptr == 0 {
        return Err(EPERM);
    }
    let mut raw = [0u8; crate::security::capability::CAP_TOKEN_WIRE_SIZE];
    if copy_from_user(raw.as_mut_ptr(), token_ptr as *const u8, raw.len()).is_err() {
        return Err(EFAULT);
    }
    let token = crate::security::capability::CapToken::from_bytes(&raw).ok_or(EPERM)?;
    crate::security::capability::verify_phoenix_fault_inject_token(token, caller_pid)
        .map_err(|_| EPERM)
}

/// Entrypoint for `SYS_EXOPHOENIX_TEST (524)` subcommands `9..=18`.
pub fn dispatch_fault_injection(
    caller_pid: u32,
    subcmd: u64,
    arg0: u64,
    arg1: u64,
    arg2: u64,
) -> i64 {
    if !caller_is_privileged_runner(caller_pid) {
        return EPERM;
    }

    if subcmd == SUBCMD_MINT_FAULT_CAP {
        if arg0 == 0 {
            return EFAULT;
        }
        let wire_len = crate::security::capability::CAP_TOKEN_WIRE_SIZE;
        if arg1 != 0 && (arg1 as usize) < wire_len {
            return EINVAL;
        }
        if check_user_buffer(arg0, wire_len, wire_len).is_err() {
            return EFAULT;
        }
        let token = match crate::security::capability::mint_phoenix_fault_inject_token(caller_pid) {
            Ok(t) => t,
            Err(e) => return e.to_kernel_errno() as i64,
        };
        let bytes = token.to_bytes();
        if copy_to_user(arg0 as *mut u8, bytes.as_ptr(), bytes.len()).is_err() {
            let _ = crate::security::capability::revoke_handle(token.object_id().as_u64() as u32);
            return EFAULT;
        }
        return token.object_id().as_u64() as i64;
    }

    // All destructive injectors require a valid `CAP_PHOENIX_FAULT_INJECT` in `arg0`.
    if let Err(errno) = verify_fault_cap_from_user(arg0, caller_pid) {
        return errno;
    }

    match subcmd {
        FAULT_KERNEL_A_PANIC => phoenix_inject_kernel_a_panic(),
        FAULT_KERNEL_A_DEADLOCK => phoenix_inject_kernel_a_deadlock(),
        FAULT_KERNEL_A_TEXT_CORRUPT => phoenix_inject_kernel_a_text_corrupt(),
        FAULT_AP_STALL_FREEZE => phoenix_inject_ap_stall_freeze(arg1),
        FAULT_STRATE1_COLD_KILL => phoenix_inject_strate1_cold_kill(arg1, arg2),
        FAULT_EXOFS_CRASH_MID_EPOCH => phoenix_inject_exofs_crash_mid_epoch(),
        FAULT_IRQ_STORM_AND_MASKED_SINCE => phoenix_inject_irq_storm_and_masked_since(caller_pid),
        FAULT_EXOVEIL_AND_P0_STRESS => phoenix_inject_exoveil_and_p0_stress(arg1, arg2),
        FAULT_DMA_IOMMU_STRESS => phoenix_inject_dma_iommu_stress(arg1),
        FAULT_CRYPTO_AEAD_NONCE_VERIFY => phoenix_inject_crypto_aead_nonce_verify(),
        _ => EINVAL,
    }
}

//! A processor that does not answer to the freeze.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::exophoenix::{handoff, ssr};
use crate::syscall::errno::{EINVAL, EIO};
use exo_phoenix_ssr::metrics::{PHOENIX_MODE_SOFT_FORCE, PHOENIX_REASON_FORCE_SYSCALL};

const AP_STALL_NONE: u32 = u32::MAX;
static AP_STALL_TARGET_SLOT: AtomicU32 = AtomicU32::new(AP_STALL_NONE);
static AP_STALL_OCCURRED: AtomicBool = AtomicBool::new(false);

/// Checked by `interrupts::handle_freeze_ipi()` on peer APs during `F2` (`CORR-33`).
pub(crate) fn consume_ap_stall_for_slot(slot: usize) -> bool {
    let target = AP_STALL_TARGET_SLOT.load(Ordering::Acquire);
    if target != AP_STALL_NONE && target as usize == slot {
        if AP_STALL_TARGET_SLOT
            .compare_exchange(target, AP_STALL_NONE, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            AP_STALL_OCCURRED.store(true, Ordering::Release);
            return true;
        }
    }
    false
}

/// Consumes whether a controlled `F2` AP stall occurred during the last freeze timeout.
pub(crate) fn take_controlled_ap_stall_occurred() -> bool {
    AP_STALL_OCCURRED.swap(false, Ordering::AcqRel)
}

/// `F2` (P6.1 / `CORR-33`):
/// - `target_slot == 0`: nominal SMP freeze across all online CPUs, returns `(online_cpus << 16) | acked_peers`.
/// - `target_slot > 0`: arms `FAULT_AP_STALL_FREEZE` on `target_slot`, proves 100 ms `CORR-33`
///   bounded wait + `FREEZE_ACK_DEAD (0xDEAD_0001)` + `DEGRADED=1` without global deadlock,
///   returns `delta_s0_freeze_us as i64`.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_ap_stall_freeze(target_slot: u64) -> i64 {
    let online = crate::arch::x86_64::smp::init::smp_cpu_count().max(1);
    if target_slot == 0 {
        let Ok(rec) = handoff::force_phoenix_switch_cycle_with_mode(
            PHOENIX_REASON_FORCE_SYSCALL,
            PHOENIX_MODE_SOFT_FORCE,
        ) else {
            return EIO;
        };
        if rec.is_degraded() {
            return EIO;
        }
        let acked = handoff::count_acked_peer_cores();
        return (((online as u64) << 16) | (acked as u64)) as i64;
    }

    if online < 2 {
        // Cannot stall a peer AP when running `-smp 1`.
        return EINVAL;
    }
    let slot = (target_slot as u32).min(online - 1).max(1);
    AP_STALL_OCCURRED.store(false, Ordering::Release);
    AP_STALL_TARGET_SLOT.store(slot, Ordering::Release);

    let Ok(rec) = handoff::force_phoenix_switch_cycle_with_mode(
        PHOENIX_REASON_FORCE_SYSCALL,
        PHOENIX_MODE_SOFT_FORCE,
    ) else {
        AP_STALL_TARGET_SLOT.store(AP_STALL_NONE, Ordering::Release);
        return EIO;
    };
    AP_STALL_TARGET_SLOT.store(AP_STALL_NONE, Ordering::Release);

    if !rec.is_degraded() {
        return EIO;
    }
    let slot_ack = unsafe {
        ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot as usize)).load(Ordering::Acquire)
    };
    if slot_ack != ssr::FREEZE_ACK_DEAD {
        return EIO;
    }
    // Verify bounded CORR-33 timeout was roughly ~100 ms (>= 60 ms to tolerate TCG clock jitter).
    if rec.delta_s0_freeze_us < 60_000 {
        return EIO;
    }
    rec.delta_s0_freeze_us as i64
}

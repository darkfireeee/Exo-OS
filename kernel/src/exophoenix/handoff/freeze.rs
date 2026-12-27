//! Stops the other processors, and counts those that have answered.

#[cfg(not(test))]
use core::fmt::Write as _;
use core::sync::atomic::Ordering;

use crate::arch::x86_64::apic::{self, ipi, local_apic, x2apic};
use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::idt;
use crate::exophoenix::ssr;
#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;
use super::IOMMU_DRAIN_CONFIRMED;
#[cfg(not(test))]
use super::flags::has_other_mapped_cores;
use super::flags::{
    HANDOFF_FREEZE_ACK_ALL, current_slot, for_each_mapped_apic_slot, set_handoff_flag_release,
};

/// CORR-33 bounded SMP freeze timeout: 100 ms (eliminates global deadlock on stalled AP).
pub const FREEZE_TIMEOUT_MS: u64 = 100;
#[cfg(not(test))]
const TLB_SHOOTDOWN_TIMEOUT_MS: u64 = 10;

const ICR_DM_INIT_X2APIC: u64 = 0b101 << 8;
const ICR_TRIGGER_LEVEL: u64 = 1 << 15;
const ICR_LEVEL_ASSERT: u64 = 1 << 14;

pub(super) fn reset_freeze_acks_for_targets(self_slot: Option<usize>) {
    let mut seen_slots = [0u64; 4];
    for_each_mapped_apic_slot(|_, slot| {
        if Some(slot) == self_slot {
            return;
        }
        if !super::super::take_slot_once(&mut seen_slots, slot) {
            return;
        }
        // SAFETY: offset bounded by stage0 slot map.
        unsafe {
            ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).store(0, Ordering::Release);
        }
    });
}

fn all_freeze_acks_observed(self_slot: Option<usize>) -> bool {
    let mut seen_slots = [0u64; 4];
    let mut all_ok = true;

    for_each_mapped_apic_slot(|_, slot| {
        if !all_ok {
            return;
        }
        if Some(slot) == self_slot {
            return;
        }
        if !super::super::take_slot_once(&mut seen_slots, slot) {
            return;
        }
        // SAFETY: offset bounded by stage0 slot map.
        let ack =
            unsafe { ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).load(Ordering::Acquire) };
        if ack != ssr::FREEZE_ACK_DONE && ack != ssr::TLB_ACK_DONE {
            all_ok = false;
        }
    });

    all_ok
}

pub(super) fn send_freeze_ipi_broadcast_except_self() {
    if apic::is_x2apic() {
        x2apic::broadcast_ipi_except_self_x2apic(idt::VEC_EXOPHOENIX_FREEZE);
    } else {
        local_apic::broadcast_ipi_except_self(idt::VEC_EXOPHOENIX_FREEZE);
    }
}

/// CORR-33 bounded SMP freeze wait (100 ms via calibrated TSC).
///
/// If any peer AP fails to acknowledge within `FREEZE_TIMEOUT_MS`, marks its SSR slot
/// `FREEZE_ACK_DEAD (0xDEAD_0001)` and logs to `ExoLedger` without causing a global deadlock.
pub(super) fn wait_freeze_ack_and_drain_timeout_corr33(self_slot: Option<usize>) -> bool {
    let start_tsc = tsc::read_tsc();
    let timeout_cycles = tsc::tsc_ms_to_cycles(FREEZE_TIMEOUT_MS).max(1);

    loop {
        let acks_ok = all_freeze_acks_observed(self_slot);
        let drain_ok = IOMMU_DRAIN_CONFIRMED.load(Ordering::Acquire);
        if acks_ok && drain_ok {
            set_handoff_flag_release(HANDOFF_FREEZE_ACK_ALL);
            return true;
        }

        if tsc::read_tsc().wrapping_sub(start_tsc) >= timeout_cycles {
            // Mark every non-responding AP slot `FREEZE_ACK_DEAD` (`CORR-33`).
            let mut seen = [0u64; 4];
            for_each_mapped_apic_slot(|_, slot| {
                if Some(slot) == self_slot || !super::super::take_slot_once(&mut seen, slot) {
                    return;
                }
                let ack = unsafe {
                    ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).load(Ordering::Acquire)
                };
                if ack != ssr::FREEZE_ACK_DONE && ack != ssr::TLB_ACK_DONE {
                    unsafe {
                        ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot))
                            .store(ssr::FREEZE_ACK_DEAD, Ordering::Release);
                    }
                    crate::security::exoledger::exo_ledger_append(
                        crate::security::exoledger::ActionTag::Custom {
                            tag: 0xDEAD_0AC4, // CORR-33 DEAD_ACK
                            data: slot as u64,
                        },
                    );
                }
            });
            return false;
        }

        core::hint::spin_loop();
    }
}

/// Counts how many peer cores acknowledged the most recent freeze IPI (`FREEZE_ACK_DONE` / `TLB_ACK_DONE`).
pub fn count_acked_peer_cores() -> u32 {
    let self_slot = current_slot();
    let mut seen = [0u64; 4];
    let mut count = 0u32;
    for_each_mapped_apic_slot(|_, slot| {
        if Some(slot) == self_slot || !super::super::take_slot_once(&mut seen, slot) {
            return;
        }
        let ack =
            unsafe { ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).load(Ordering::Acquire) };
        if ack == ssr::FREEZE_ACK_DONE || ack == ssr::TLB_ACK_DONE {
            count = count.saturating_add(1);
        }
    });
    count
}

fn send_init_ipi_to_apic(apic_id: u8) {
    if apic::is_x2apic() {
        let icr =
            ((apic_id as u64) << 32) | ICR_LEVEL_ASSERT | ICR_TRIGGER_LEVEL | ICR_DM_INIT_X2APIC;
        x2apic::x2apic_write_icr(icr);
    } else {
        ipi::send_init_ipi(apic_id);
    }
}

pub(super) fn send_init_ipi_to_resistant_cores(self_slot: Option<usize>) {
    for_each_mapped_apic_slot(|apic_id, slot| {
        if Some(slot) == self_slot {
            return;
        }
        // SAFETY: offset bounded by stage0 slot map.
        let ack =
            unsafe { ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).load(Ordering::Acquire) };
        if ack != ssr::FREEZE_ACK_DONE && ack != ssr::TLB_ACK_DONE {
            send_init_ipi_to_apic(apic_id);
        }
    });
}

#[cfg(not(test))]
pub(super) fn post_switch_smp_coherency(self_slot: Option<usize>) {
    // P6.2: 1. Local CR3 reload & KPTI shadow PML4 sync if KPTI active.
    let cr3_now = crate::arch::x86_64::read_cr3();
    if crate::arch::x86_64::spectre::kpti::kpti_enabled() {
        let user_cr3 = crate::arch::x86_64::spectre::kpti::current_user_cr3();
        if user_cr3 != 0 && cr3_now != 0 {
            crate::arch::x86_64::spectre::kpti::set_current_cr3(cr3_now, user_cr3);
        }
    }
    // SAFETY: local CR3 reload flushes non-global TLB entries on the coordinator core.
    unsafe {
        crate::arch::x86_64::reload_cr3();
    }

    // P6.2: 2. Global SMP TLB shootdown broadcast (`VEC_EXOPHOENIX_TLB`) if peer cores exist.
    if has_other_mapped_cores(self_slot) {
        if apic::is_x2apic() {
            x2apic::broadcast_ipi_except_self_x2apic(idt::VEC_EXOPHOENIX_TLB);
        } else {
            local_apic::broadcast_ipi_except_self(idt::VEC_EXOPHOENIX_TLB);
        }
        let start = tsc::read_tsc();
        let timeout = tsc::tsc_ms_to_cycles(TLB_SHOOTDOWN_TIMEOUT_MS).max(1);
        while tsc::read_tsc().wrapping_sub(start) < timeout {
            let mut all_tlb = true;
            let mut seen = [0u64; 4];
            for_each_mapped_apic_slot(|_, slot| {
                if !all_tlb || Some(slot) == self_slot || !super::super::take_slot_once(&mut seen, slot) {
                    return;
                }
                let ack = unsafe {
                    ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).load(Ordering::Acquire)
                };
                if ack != ssr::TLB_ACK_DONE && ack != ssr::FREEZE_ACK_DEAD {
                    all_tlb = false;
                }
            });
            if all_tlb {
                break;
            }
            core::hint::spin_loop();
        }
    }
}

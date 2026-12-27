//! What both kernels read and write to agree: the state of the handoff, and the slots.

#[cfg(not(test))]
use core::fmt::Write as _;
use core::sync::atomic::Ordering;

use crate::arch::x86_64::apic::{local_apic, x2apic};
use crate::arch::x86_64::cpu::msr;
use crate::exophoenix::{ssr, stage0};
#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;

pub(super) const HANDOFF_NORMAL: u64 = ssr::HANDOFF_NORMAL;
pub(super) const HANDOFF_FREEZE_REQ: u64 = ssr::HANDOFF_FREEZE_REQ;
pub(super) const HANDOFF_FREEZE_ACK_ALL: u64 = ssr::HANDOFF_FREEZE_ACK_ALL;
pub(super) const HANDOFF_B_ACTIVE: u64 = ssr::HANDOFF_B_ACTIVE;

#[inline(always)]
pub(super) fn current_apic_id() -> u32 {
    match stage0::B_FEATURES.apic_mode() {
        stage0::BootApicMode::X2Apic => {
            // SAFETY: x2APIC active and MSR X2APIC_ID readable.
            unsafe { msr::read_msr(x2apic::X2APIC_ID) as u32 }
        }
        stage0::BootApicMode::XApic => {
            // High-fixmap LAPIC ID read (safe under userspace CR3).
            local_apic::lapic_id()
        }
    }
}

#[inline(always)]
pub(super) fn current_slot() -> Option<usize> {
    stage0::apic_slot(current_apic_id())
}

#[inline(always)]
pub(super) fn read_apic_timestamp_ticks() -> u32 {
    match stage0::B_FEATURES.apic_mode() {
        stage0::BootApicMode::X2Apic => {
            // SAFETY: x2APIC MSR read of current counter.
            unsafe { msr::read_msr(x2apic::X2APIC_TIMER_CCR) as u32 }
        }
        stage0::BootApicMode::XApic => local_apic::timer_current_count(),
    }
}

#[inline(always)]
pub(super) fn set_handoff_flag_release(v: u64) {
    // SAFETY: valid SSR offset; Release ordering enforced (S9).
    unsafe {
        ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).store(v, Ordering::Release);
    }
}

#[inline(always)]
pub(super) fn handoff_flag_acquire() -> u64 {
    // SAFETY: valid SSR offset; Acquire read enforced (S9).
    unsafe { ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).load(Ordering::Acquire) }
}

pub(super) fn for_each_mapped_apic_slot(mut f: impl FnMut(u8, usize)) {
    for apic_id in 0u16..=255u16 {
        let apic = apic_id as u8;
        if let Some(slot) = stage0::apic_slot(apic as u32) {
            f(apic, slot);
        }
    }
}

#[cfg(not(test))]
pub(super) fn has_other_mapped_cores(self_slot: Option<usize>) -> bool {
    let mut found_other = false;
    for_each_mapped_apic_slot(|_, slot| {
        if Some(slot) != self_slot {
            found_other = true;
        }
    });
    found_other
}

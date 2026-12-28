//! ExoPhoenix handlers for reserved vectors.
//! Absolute rule: lock-free, zero allocation, atomics + MSR/CR3 only.

use core::sync::atomic::Ordering;

use crate::arch::x86_64::apic::{local_apic, x2apic};
use crate::arch::x86_64::cpu::{msr, tsc};
use crate::memory::{phys_to_virt, PhysAddr};
use crate::scheduler::core::task::ThreadControlBlock;

use super::ssr;
use super::stage0;

/// CORR-33 bounded wait ceiling for frozen APs (100 ms + safety margin so BSP always exits first).
const AP_WAKE_SAFETY_TIMEOUT_MS: u64 = 250;

#[inline(always)]
fn current_apic_id() -> u32 {
    match stage0::B_FEATURES.apic_mode() {
        stage0::BootApicMode::X2Apic => {
            // SAFETY: x2APIC active and MSR X2APIC_ID readable.
            unsafe { msr::read_msr(x2apic::X2APIC_ID) as u32 }
        }
        stage0::BootApicMode::XApic => {
            // Use the high-fixmap LAPIC base mapped in ALL CR3s (safe under userspace CR3).
            local_apic::lapic_id()
        }
    }
}

#[inline(always)]
fn current_slot() -> Option<usize> {
    stage0::apic_slot(current_apic_id())
}

#[inline(always)]
fn apic_ack() {
    match stage0::B_FEATURES.apic_mode() {
        stage0::BootApicMode::X2Apic => {
            // SAFETY: x2APIC active; EOI via dedicated MSR.
            unsafe {
                msr::write_msr(x2apic::X2APIC_EOI, 0);
            }
        }
        stage0::BootApicMode::XApic => {
            // High-fixmap EOI write (safe under userspace CR3).
            local_apic::eoi();
        }
    }
}

unsafe fn save_current_fpu_before_freeze_ack() {
    let tcb_raw = unsafe { crate::arch::x86_64::smp::percpu::try_read_current_tcb() }.unwrap_or(0);
    if tcb_raw == 0 {
        return;
    }

    let tcb = &mut *(tcb_raw as *mut ThreadControlBlock);
    if !tcb.fpu_loaded() {
        return;
    }

    if crate::scheduler::fpu::lazy::cr0_ts_is_set() {
        tcb.set_fpu_loaded(false);
        return;
    }

    crate::scheduler::fpu::xsave_current(tcb);
    crate::scheduler::fpu::lazy::cr0_set_ts();
}

/// Answers a freeze request that this CPU has not seen, because it waits with its interrupts off.
#[inline]
pub fn answer_pending_freeze() {
    // SAFETY: valid words of the SSR window, only read.
    let is_asked = unsafe { ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).load(Ordering::Acquire) } == ssr::HANDOFF_FREEZE_REQ;
    let is_answered = |slot| {
        // SAFETY: same.
        let ack = unsafe { ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).load(Ordering::Acquire) };
        ack != 0
    };
    if is_asked && !current_slot().is_none_or(is_answered) {
        // SAFETY: ring 0 with interrupts off, as in the interrupt. Its later delivery does nothing
        // more than a second answer.
        unsafe { handle_freeze_ipi() };
    }
}

/// Until the switch is over, or this processor was given up for dead, or for as long as a switch may last.
fn wait_for_the_end(slot_opt: Option<usize>) {
    let deadline = tsc::read_tsc().wrapping_add(tsc::tsc_ms_to_cycles(AP_WAKE_SAFETY_TIMEOUT_MS));
    loop {
        let handoff = unsafe { ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).load(Ordering::Acquire) };
        if handoff == ssr::HANDOFF_B_ACTIVE || handoff == ssr::HANDOFF_NORMAL {
            break;
        }
        if let Some(slot) = slot_opt {
            let slot_state = unsafe {
                ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)).load(Ordering::Acquire)
            };
            if slot_state == ssr::FREEZE_ACK_DEAD {
                break;
            }
        }
        if tsc::read_tsc().wrapping_sub(deadline) < (u64::MAX / 2) {
            break;
        }

        crate::arch::x86_64::cpu_pause();
    }
}

/// For an NMI: a switch asks everybody to stop, and this processor did not hear it, with its interrupts off. It stops here, in the
/// middle of whatever it does, and goes on afterwards as if nothing had happened. False if this is not what the NMI is about.
pub fn answer_by_nmi() -> bool {
    // SAFETY: a word of the SSR window, only read.
    let is_asked = unsafe { ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).load(Ordering::Acquire) } == ssr::HANDOFF_FREEZE_REQ;
    let Some(slot) = current_slot().filter(|_| is_asked) else { return false };
    #[cfg(feature = "phoenix-fault-injection")]
    if super::fault_inject::is_a_processor_stalled() {
        return false;
    }
    // SAFETY: the answer of this processor.
    let answer = unsafe { ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)) };
    if answer.compare_exchange(0, ssr::FREEZE_ACK_DONE, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return false;
    }
    wait_for_the_end(Some(slot));
    true
}

/// ExoPhoenix Freeze IPI (`VEC_EXOPHOENIX_FREEZE = 0xF0`).
///
/// - CLI (maskable IRQs off; NMI remains possible by x86 design)
/// - Conditional FPU XSAVE + CR0.TS=1 before ACK (`CORR-15`)
/// - Save kstack/TSC snapshot into `SSR_PMC_OFFSET + slot * 64`
/// - Write `FREEZE_ACK_DONE` with Release ordering + `sfence`
/// - Bounded wait until Kernel B resumption (`CORR-33`)
pub unsafe fn handle_freeze_ipi() {
    crate::arch::x86_64::disable_interrupts();

    save_current_fpu_before_freeze_ack();

    let slot_opt = current_slot();
    if let Some(slot) = slot_opt {
        // Save kstack + TSC checkpoint into this core's 64-byte SSR PMC slot.
        let ssr_base = phys_to_virt(PhysAddr::new(ssr::SSR_BASE)).as_u64() as usize;
        let slot_base = ssr_base + ssr::pmc_snapshot_offset(slot);
        let cur_rsp = if cfg!(all(target_arch = "x86_64", target_os = "none")) {
            crate::arch::x86_64::read_rsp()
        } else {
            0
        };
        unsafe {
            core::ptr::write_volatile(slot_base as *mut u64, cur_rsp);
            core::ptr::write_volatile((slot_base + 8) as *mut u64, tsc::read_tsc());
        }

        // Fault-injection hook (`F2` / `CORR-33`): when armed on this AP slot, deliberately
        // withhold `FREEZE_ACK_DONE` so the coordinator proves the 100 ms timeout + `0xDEAD_ACK`.
        #[cfg(feature = "phoenix-fault-injection")]
        let stall_this_ap = super::fault_inject::consume_ap_stall_for_slot(slot);
        #[cfg(not(feature = "phoenix-fault-injection"))]
        let stall_this_ap = false;

        if !stall_this_ap {
            // Only the first answer counts: this one may come after the processor was declared dead, or be the
            // interrupt of a request that `answer_pending_freeze` has already answered.
            // SAFETY: fixed/reserved physical SSR; offset bounded via slot map.
            let answer = unsafe { ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot)) };
            let _ = answer.compare_exchange(0, ssr::FREEZE_ACK_DONE, Ordering::AcqRel, Ordering::Acquire);
            crate::arch::x86_64::store_fence();
        }
    }

    wait_for_the_end(slot_opt);
    apic_ack();
}

/// 0xF1 — PMC snapshot (heuristic, never single source of truth).
pub unsafe fn handle_pmc_snapshot_ipi() {
    if !stage0::B_FEATURES.pmc_available() {
        apic_ack();
        return;
    }

    let Some(slot) = current_slot() else {
        apic_ack();
        return;
    };

    let base = phys_to_virt(PhysAddr::new(ssr::SSR_BASE)).as_u64() as usize
        + ssr::pmc_snapshot_offset(slot);

    for i in 0..4u32 {
        // SAFETY: MSR access conditioned by pmc_available.
        let evtsel = unsafe { msr::read_msr(msr::MSR_IA32_PERFEVTSEL0 + i) };
        // SAFETY: ditto, sequential PMC bank IA32_PMC0..3.
        let ctr = unsafe { msr::read_msr(msr::MSR_IA32_PMC0 + i) };

        // SAFETY: volatile writes in SSR dedicated to current slot.
        unsafe {
            core::ptr::write_volatile((base + (i as usize) * 16) as *mut u64, evtsel);
            core::ptr::write_volatile((base + (i as usize) * 16 + 8) as *mut u64, ctr);
        }
    }

    apic_ack();
}

/// 0xF2 — Local global TLB flush (reload CR3 + KPTI shadow sync) + ACK.
pub unsafe fn handle_tlb_flush_ipi() {
    crate::arch::x86_64::disable_interrupts();

    // SAFETY: reload current CR3 to invalidate local TLB.
    unsafe {
        crate::arch::x86_64::reload_cr3();
    }

    if let Some(slot) = current_slot() {
        // SAFETY: fixed/reserved physical SSR; offset bounded via slot map.
        // Preserve `FREEZE_ACK_DEAD` (`CORR-33`) for post-cycle audit until the next freeze reset.
        unsafe {
            let cell = ssr::ssr_atomic_u32(ssr::freeze_ack_offset(slot));
            if cell.load(Ordering::Acquire) != ssr::FREEZE_ACK_DEAD {
                cell.store(ssr::TLB_ACK_DONE, Ordering::Release);
            }
        }
    }

    apic_ack();
}

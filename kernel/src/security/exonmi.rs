//! ExoNmi — the watch that does not depend on the clock of any processor.
//!
//! A processor that is stuck is found by the clock of another one, or by its own (`exophoenix/stall_watch.rs`). If the clock
//! is what is stuck, nobody is left: its code is the same on all of them, and a machine may have one processor only. So a
//! timer of the board (HPET), that has nothing to do with them, sends an interrupt that nothing masks (NMI) to every
//! processor twice a second. One that finds that its clock has not moved since the last one, twice, while its processor is at
//! work in the kernel, gives this work up as after a fault.
//!
//! In a program, a clock that does not move any more is only started again.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::arch::x86_64::acpi::hpet;
use crate::arch::x86_64::apic::{io_apic, local_apic};
use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::exceptions::ExceptionFrame;
use crate::arch::x86_64::smp::{kernel_lock, percpu};
use crate::arch::x86_64::time::sources::pit;
use crate::exophoenix::{ssr, stall_watch, task_kill, vote};
use crate::scheduler::stats::per_cpu;

/// Between two interrupts.
const PERIOD_MS: u64 = 500;
/// How many of them must find a processor where it was before.
const STRIKES: u64 = 2;
/// The same for one that waits for a disk, that may have to start.
const DEVICE_STRIKES: u64 = 10_000 / PERIOD_MS;
/// One that waits for its turn all this time: either nobody has left the kernel meanwhile, and nobody will, or it was forgotten.
const DOOR_STRIKES: u64 = 15_000 / PERIOD_MS;

static IS_ON: AtomicBool = AtomicBool::new(false);

/// What the last interrupt has found on a processor.
struct Seen {
    ticks: AtomicU64,
    strikes: AtomicU64,
    /// When the last strike was counted (TSC).
    at: AtomicU64,
    /// [`kernel_lock::stay`] at the first strike.
    stay: AtomicU32,
}

impl Seen {
    const fn new() -> Self {
        Self { ticks: AtomicU64::new(0), strikes: AtomicU64::new(0), at: AtomicU64::new(0), stay: AtomicU32::new(0) }
    }
}

static SEEN: [Seen; percpu::MAX_CPUS] = [const { Seen::new() }; percpu::MAX_CPUS];

/// Starts the watch, once the clocks run. False if the board has no such timer.
pub fn start() -> bool {
    // The line of the older timer may be the only one that is free: its interrupts would come by it as well.
    pit::stop_ticking();
    let is_on = hpet::send_regularly(PERIOD_MS, io_apic::is_unused).is_some_and(io_apic::send_nmi_to_all);
    IS_ON.store(is_on, Ordering::Release);
    is_on
}

/// How many times in a row the clock of this processor was found where it was. `None` if it is `now` too soon to look again, less
/// than `least` after the last time: anything on the board can send an NMI, and those of others say nothing of how long it was.
fn strikes(seen: &Seen, ticks: u64, now: u64, least: u64) -> Option<u64> {
    let has_moved = seen.ticks.swap(ticks, Ordering::Relaxed) != ticks;
    if !has_moved && now.wrapping_sub(seen.at.load(Ordering::Relaxed)) < least {
        return None;
    }
    seen.at.store(now, Ordering::Relaxed);
    if has_moved {
        seen.strikes.store(0, Ordering::Relaxed);
        return Some(0);
    }
    Some(seen.strikes.fetch_add(1, Ordering::Relaxed) + 1)
}

/// NMI hook, for one that nobody else has asked for. Returns `true` if it may come from the timer.
pub fn handle_nmi(frame: &mut ExceptionFrame) -> bool {
    let Some(me) = percpu::try_current_cpu_id().filter(|_| IS_ON.load(Ordering::Acquire)) else { return false };
    let seen = &SEEN[me as usize];
    let ticks = per_cpu::ticks(me as usize).wrapping_add(stall_watch::signs(me as usize));
    // An interrupt that was held back comes closer to the next one.
    let Some(strikes) = strikes(seen, ticks, tsc::read_tsc(), tsc::tsc_ms_to_cycles(PERIOD_MS / 2)) else { return true };
    if strikes <= 1 {
        seen.stay.store(kernel_lock::stay(), Ordering::Relaxed);
    }
    if strikes < STRIKES {
        return true;
    }
    if !frame.from_kernel() {
        local_apic::rearm_scheduler_timer_tick();
        return true;
    }
    let is_at_the_door = kernel_lock::is_at_the_door(me);
    if is_at_the_door && strikes >= DOOR_STRIKES && stall_watch::is_on() && kernel_lock::stay() == seen.stay.load(Ordering::Relaxed) {
        // All that could be done about the one inside was done, again and again.
        task_kill::report_halt("personne ne sort du noyau", frame.rip, task_kill::HaltReason::Hopeless);
    }
    // One that waits for its turn is not the one that is stuck.
    let waits_for_a_device = stall_watch::is_waiting_for_a_device(me) && !vote::was_damaged_lately();
    let is_patient = is_at_the_door && strikes < DOOR_STRIKES || waits_for_a_device && strikes < DEVICE_STRIKES;
    if is_patient {
        vote::something_has_failed();
    } else if stall_watch::is_on() {
        seen.strikes.store(0, Ordering::Relaxed);
        ssr::record_nmi_strikes(strikes);
        stall_watch::give_up_what_was_interrupted(frame);
    }
    true
}

/// Checks the sealed IDT from the NMI path and requests ExoPhoenix handoff on
/// descriptor tampering.
///
/// NMI-safe: volatile IDT reads and atomics only.
pub fn exonmi_check_idt_integrity() {
    if crate::arch::x86_64::idt::idt_integrity_ok() {
        return;
    }

    // SAFETY: validated low-level operation — see block documentation.
    unsafe {
        ssr::ssr_atomic(ssr::SSR_HANDOFF_FLAG).store(ssr::HANDOFF_FREEZE_REQ, Ordering::Release);
    }

    loop {
        core::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn only_a_clock_that_stays_where_it_is_counts() {
        let seen = Seen::new();
        let found: Vec<u64> = (1u64..).zip([5, 5, 5, 6, 7, 7, 6, 6, 6, 6]).filter_map(|(turn, ticks)| strikes(&seen, ticks, turn * 500, 250)).collect();
        assert_eq!(found, [0, 1, 2, 0, 0, 1, 0, 1, 2, 3]);
    }

    /// The older timer of the board sends 18 interrupts a second. By the same line, they made a second of 50 ms.
    #[test]
    fn interrupts_of_others_do_not_make_time_go_faster() {
        let seen = Seen::new();
        assert_eq!(strikes(&seen, 7, 1000, 250), Some(0));
        let found: Vec<u64> = (1..=60).filter_map(|turn| strikes(&seen, 7, 1000 + turn * 50, 250)).collect();
        // Three seconds, whatever comes meanwhile: never more than one for each half of a period.
        assert_eq!(found, (1..=12).collect::<Vec<u64>>());
        // It has moved: this is seen at once, even by one of them.
        assert_eq!(strikes(&seen, 8, 4010, 250), Some(0));
        assert_eq!(strikes(&seen, 8, 4060, 250), None);
        assert_eq!(strikes(&seen, 8, 4500, 250), Some(1));
    }
}

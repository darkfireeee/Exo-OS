//! A long system call makes room for the others.
//!
//! A system call runs with interrupts off, and usually alone in the kernel. One that works on hundreds of megabytes
//! would stop every processor until its end: one program could freeze the machine again and again. Those that can be
//! that long stop between two pieces of work.

use super::choose::{maybe_yield_kthread, schedule_current_if_needed};
use super::current::{current_thread_raw, LAST_VRUNTIME_TSC};
use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::smp::{kernel_lock, percpu};
use crate::scheduler::core::preempt::PreemptGuard;
use crate::scheduler::stats::per_cpu;
use crate::scheduler::sync::held;
use core::sync::atomic::Ordering;

/// How long the others wait: two ticks of the clock.
const TURN_MS: u64 = 2;

/// To be called between two pieces of work. After a while, it lets in the interrupts, the other processors, and the
/// thread whose turn it is.
///
/// What the caller has looked at before may have changed: only what it owns is still true. `harmless_locks` counts the
/// locks that it has and that others wait for by sleeping. With any other one, nothing happens.
#[inline]
pub fn make_room(harmless_locks: u32) {
    if cfg!(test) {
        return;
    }
    // The clock of the scheduler counts at each tick and at each switch.
    let last = LAST_VRUNTIME_TSC.get(percpu::current_cpu_id() as usize).map_or(0, |last| last.load(Ordering::Relaxed));
    if last != 0 && tsc::read_tsc().saturating_sub(last) >= tsc::tsc_ms_to_cycles(TURN_MS) {
        let_everybody_in(harmless_locks);
    }
}

#[cold]
fn let_everybody_in(harmless_locks: u32) {
    let thread = current_thread_raw();
    let has_others = |thread: &super::ThreadControlBlock| thread.held_locks() != harmless_locks;
    // SAFETY: the current thread is alive.
    if PreemptGuard::depth() != 0 || !held::tracking_enabled() || unsafe { thread.as_ref() }.is_none_or(has_others) {
        return;
    }
    if crate::arch::x86_64::read_rflags() & (1 << 9) != 0 {
        // A thread of the kernel: the interrupts come in by themselves.
        maybe_yield_kthread();
    } else {
        // The handlers expect to be alone.
        kernel_lock::be_alone();
        per_cpu::inc_rooms(percpu::current_cpu_id() as usize);
        // SAFETY: Ring 0 with the IDT in place, on the stack of the task, that has no lock that a handler wants.
        unsafe { crate::arch::x86_64::interrupt_window() };
        // Not as one that asks for it: what this thread has had counts, as if the clock had interrupted its program.
        // SAFETY: a system call that has no lock that anybody spins for.
        unsafe { schedule_current_if_needed() };
    }
    kernel_lock::let_others_in();
}

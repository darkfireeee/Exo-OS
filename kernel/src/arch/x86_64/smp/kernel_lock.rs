//! # arch/x86_64/smp/kernel_lock.rs — One processor at a time in the kernel
//!
//! Programs run on every processor, but the kernel was written for one: its system calls expect
//! that nothing else happens in the kernel until they sleep or yield. This lock keeps that true.
//!
//! - It belongs to a processor, not to a task. It is taken on the way in, from user mode or from
//!   `hlt`, and given back on the way out. A switch between two tasks keeps it.
//! - It is fair: processors enter in the order in which they came.
//! - A system call takes it once it has been checked, and only if it needs more than its own program
//!   and the clock (`syscall/dispatch`).
//! - A processor that waits has its interrupts off, so it does here what the others need from it:
//!   forgetting address translations, and stopping for ExoPhoenix.
//! - Handlers of those same requests, and of errors of the machine, never take it (`stubs.rs`).
//!
//! What a program may run at the same time as another one is in `scheduler/smp/placement.rs`.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::percpu;
use crate::arch::x86_64::cpu::tsc;
use crate::exophoenix::{interrupts, stall_watch};
use crate::memory::virt::address_space::tlb;

const NOBODY: u32 = u32::MAX;

/// False while a single processor runs tasks: there is then nothing to protect.
static IS_USED: AtomicBool = AtomicBool::new(false);
static NEXT_TICKET: AtomicU32 = AtomicU32::new(0);
static SERVED_TICKET: AtomicU32 = AtomicU32::new(0);
static OWNER: AtomicU32 = AtomicU32::new(NOBODY);
/// Last time (TSC) the owner showed that it was not stuck.
static LAST_SIGN: AtomicU64 = AtomicU64::new(0);

/// Starts the use of the lock. The calling processor has it from then on.
///
/// # Safety
/// Once, by the only processor that runs tasks, with its interrupts off.
pub unsafe fn start() {
    NEXT_TICKET.store(1, Ordering::Relaxed);
    SERVED_TICKET.store(0, Ordering::Relaxed);
    OWNER.store(percpu::current_cpu_id(), Ordering::Relaxed);
    sign_of_life();
    IS_USED.store(true, Ordering::Release);
}

/// True once every processor may run tasks.
pub fn is_used() -> bool {
    IS_USED.load(Ordering::Acquire)
}

/// The processor that is in the kernel.
pub fn owner() -> Option<u32> {
    Some(OWNER.load(Ordering::Acquire)).filter(|&cpu| cpu != NOBODY)
}

/// Called by the owner when its clock ticks: it works, even if this takes long.
pub fn sign_of_life() {
    LAST_SIGN.store(tsc::read_tsc(), Ordering::Release);
}

/// Time (TSC cycles) since the owner showed that it was not stuck.
pub fn silence() -> u64 {
    tsc::read_tsc().saturating_sub(LAST_SIGN.load(Ordering::Acquire))
}

/// Enters the kernel. Returns true if [`kernel_lock_leave`] must be called on the way out, and
/// false if this processor was already in the kernel.
///
/// Interrupts must be off.
#[no_mangle]
pub extern "C" fn kernel_lock_enter() -> bool {
    if !is_used() {
        return false;
    }
    let me = percpu::current_cpu_id();
    if OWNER.load(Ordering::Acquire) == me {
        return false;
    }
    let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
    while SERVED_TICKET.load(Ordering::Acquire) != ticket {
        answer_others(me);
        core::hint::spin_loop();
    }
    OWNER.store(me, Ordering::Release);
    sign_of_life();
    true
}

/// Leaves the kernel, if this processor is in it.
///
/// Interrupts must be off, and stay so until user mode or `hlt`.
#[no_mangle]
pub extern "C" fn kernel_lock_leave() {
    if is_used() && OWNER.load(Ordering::Acquire) == percpu::current_cpu_id() {
        OWNER.store(NOBODY, Ordering::Release);
        // Only the owner writes here.
        SERVED_TICKET.store(SERVED_TICKET.load(Ordering::Relaxed).wrapping_add(1), Ordering::Release);
    }
}

/// Lets the other processors in, if one waits. For a task that waits for something while it stays
/// in the kernel: what it waits for may have to come from another processor.
///
/// To be called only where another task could run: what the kernel keeps may change here.
pub fn let_others_in() {
    let is_awaited = NEXT_TICKET.load(Ordering::Relaxed) != SERVED_TICKET.load(Ordering::Relaxed).wrapping_add(1);
    if !is_used() || owner() != Some(percpu::current_cpu_id()) || !is_awaited {
        return;
    }
    let _interrupts_off = crate::arch::x86_64::irqs_off();
    kernel_lock_leave();
    kernel_lock_enter();
}

/// What the owner may be waiting for, done without the interrupt that asks for it.
#[inline]
fn answer_others(me: u32) {
    tlb::answer_pending(me);
    interrupts::answer_pending_freeze();
    stall_watch::check_owner();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_used_before_the_start() {
        assert!(!kernel_lock_enter());
        kernel_lock_leave();
        let_others_in();
        assert_eq!(owner(), None);
    }
}

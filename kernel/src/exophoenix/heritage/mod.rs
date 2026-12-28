//! What a kernel that gives its place (`spare.rs`) leaves to the one that takes it.
//!
//! The new kernel starts as if the loader had just put it there, but the memory of the machine is still what it was. The one that
//! leaves writes a letter (`letter.rs`): what files have that the disk has not. The new one finds the letter before it gives any
//! memory to anybody, keeps the pages that it names out of the way (`memory.rs`), and makes this last save itself as soon as
//! it knows the disk (`files.rs`), before anybody reads it.
//!
//! The kernel that leaves is damaged. So its work is made of steps, on a stack of their own: one that brings a fault, that waits
//! for somebody, or that does not end, is given up, and the next one goes on. The letter is only left once it is whole, and each
//! of its pages, and of those that it names, has a seal: the new kernel takes all of it, or nothing. Without it, files are as
//! after a power cut.

mod files;
mod letter;
pub mod memory;
mod place;
#[cfg(test)]
pub mod tests;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::spare;
use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::smp::{init::smp_cpu_count, kernel_lock, percpu};
use crate::scheduler::{core::preempt, sync::held};

pub use files::save_on;

/// The step under way. 0: nobody leaves.
static STEP: AtomicU32 = AtomicU32::new(0);
/// The locks of those that were stopped are given back.
const LOCKS: u32 = 1;
/// What programs have written in files through their memory.
const MAPPED: u32 = 2;
/// What files were before an attack.
const COPIES: u32 = 3;
const FILES: u32 = 4;
const IS_OVER: u32 = 5;

/// When the step under way has last shown that it goes on (TSC).
static LAST_SIGN: AtomicU64 = AtomicU64::new(0);
const TOO_LONG_MS: u64 = 2_000;

/// Whether this kernel is writing: a fault, or a wait, is then the end of a step.
#[inline]
pub fn is_at_work() -> bool {
    (LOCKS..IS_OVER).contains(&STEP.load(Ordering::Relaxed))
}

/// Whether the step under way will not end.
pub fn is_stuck() -> bool {
    is_at_work() && tsc::read_tsc().saturating_sub(LAST_SIGN.load(Ordering::Relaxed)) > tsc::tsc_ms_to_cycles(TOO_LONG_MS)
}

fn goes_on() {
    LAST_SIGN.store(tsc::read_tsc(), Ordering::Relaxed);
}

/// Writes what can be. Called again after a step that was cut: goes on with the one after it.
///
/// # Safety
/// The other processors are stopped for good, interrupts are off, and nothing that this one has interrupted will run again.
pub unsafe fn write() {
    let mut step = STEP.load(Ordering::Relaxed);
    while step < IS_OVER {
        step += 1;
        STEP.store(step, Ordering::Relaxed);
        goes_on();
        // SAFETY: caller's contract. What a step that was cut had is given back as well.
        unsafe {
            held::give_back_since(0);
            preempt::set_depth(0);
        }
        match step {
            // SAFETY: caller's contract.
            LOCKS => unsafe { give_back_all_locks() },
            MAPPED => drop(crate::syscall::fs_bridge::sync_all_shared_frames()),
            COPIES => _ = crate::security::activity::on_disk::before_a_save(),
            FILES => _ = files::write().map(spare::leave),
            _ => {}
        }
    }
}

/// Those of all threads, wherever they were stopped. What a lock protects may be in the middle of a change: it knows.
///
/// # Safety
/// As for [`write`].
unsafe fn give_back_all_locks() {
    kernel_lock::take_for_good();
    let me = percpu::current_cpu_id();
    // Those of processors come first: to go through the threads takes some of them.
    for cpu in (0..smp_cpu_count()).filter(|&cpu| cpu != me) {
        // SAFETY: caller's contract: its list is no longer used.
        unsafe { held::give_back_list(percpu::per_cpu(cpu as usize).held_end) };
    }
    super::recovery::all_threads(&mut |thread| {
        // SAFETY: a thread of the list is alive. One that runs has written its end before it was stopped, or was dealt with above:
        // an entry that is no longer used gives nothing back.
        unsafe { held::give_back_list(thread.as_ref().held_end) };
    });
}

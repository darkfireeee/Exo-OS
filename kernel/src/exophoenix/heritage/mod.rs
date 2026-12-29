//! What a kernel that gives its place (`spare.rs`) leaves to the one that takes it.
//!
//! The new kernel starts as if the loader had just put it there, but the memory of the machine is still what it was. The one that
//! leaves writes a letter (`letter.rs`): what files have that the disk has not. The new one finds the letter before it gives any
//! memory to anybody, keeps the pages that it names out of the way (`memory.rs`), and makes this last save itself as soon as
//! it knows the disk (`files.rs`), before anybody reads it. A second letter has the programs (`programs.rs`), whose memory stays
//! where it is: the new one makes them again (`again.rs`).
//!
//! The kernel that leaves is damaged. So its work is made of steps, on a stack of their own: one that brings a fault, that waits
//! for somebody, or that does not end, is given up, and the next one goes on. The letter is only left once it is whole, and each
//! of its pages, and of those that it names, has a seal: the new kernel takes all of it, or nothing. Without it, files are as
//! after a power cut.

mod again;
mod files;
mod letter;
mod maker;
pub mod memory;
mod place;
mod programs;
mod record;
mod start;
pub mod stopped;
mod tables;
#[cfg(test)]
pub mod tests;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::spare;
use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::smp::{init::smp_cpu_count, kernel_lock, percpu};
use crate::arch::x86_64::terminal::debug_write;
use crate::scheduler::{core::preempt, sync::held};

pub use again::{go_on, make_programs};
pub use files::save_on;
pub use record::{pack, unpack};

/// The step under way. 0: nobody leaves.
static STEP: AtomicU32 = AtomicU32::new(0);
/// The locks of those that were stopped are given back.
const LOCKS: u32 = 1;
/// What programs have written in files through their memory.
const MAPPED: u32 = 2;
/// What files were before an attack.
const COPIES: u32 = 3;
const FILES: u32 = 4;
const PROGRAMS: u32 = 5;
const IS_OVER: u32 = 6;

/// Those that have come to their end, with all that they had to write: the bit of its number for each.
static DONE: AtomicU32 = AtomicU32::new(0);

fn is_done(step: u32) -> bool {
    DONE.load(Ordering::Relaxed) & 1 << step != 0
}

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

/// What this kernel was writing is given up: a fault at `rip`, or somebody who would never come.
pub fn say_that_it_is_cut(why: &str, rip: u64) {
    let step = ["rien", "les verrous", "les fichiers en mémoire", "les anciennes copies", "les fichiers", "les programmes"].get(STEP.load(Ordering::Relaxed) as usize);
    debug_write("\n[ExoPhoenix] le noyau qui part n'a pas pu écrire ".as_bytes());
    debug_write(step.unwrap_or(&"rien").as_bytes());
    debug_write(b" : ");
    debug_write(why.as_bytes());
    crate::arch::x86_64::exceptions::cpu_faults::df_debug_field(b" rip=0x", rip);
    debug_write(b"\n");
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
    if step == PROGRAMS && programs::is_to_be_made_again() {
        step -= 1;
    }
    while step < IS_OVER {
        step += 1;
        STEP.store(step, Ordering::Relaxed);
        goes_on();
        // SAFETY: caller's contract. What a step that was cut had is given back as well.
        unsafe {
            held::give_back_since(0);
            preempt::set_depth(0);
        }
        let is_whole = match step {
            LOCKS => {
                // SAFETY: caller's contract.
                unsafe { give_back_all_locks() };
                true
            }
            MAPPED => crate::syscall::fs_bridge::sync_all_shared_frames().is_ok(),
            COPIES => {
                let _has_changed = crate::security::activity::on_disk::before_a_save();
                true
            }
            FILES => files::write().map(|letter| letter.map(spare::leave)).is_ok(),
            // They would find older files than those that they have written.
            PROGRAMS if !is_done(FILES) => {
                debug_write("\n[ExoPhoenix] aucun programme n'est gardé : ce qu'ils ont écrit est perdu\n".as_bytes());
                false
            }
            // SAFETY: caller's contract.
            PROGRAMS => unsafe { programs::write() }.map(spare::leave_programs).is_some(),
            _ => true,
        };
        DONE.fetch_or(u32::from(is_whole) << step, Ordering::Relaxed);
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

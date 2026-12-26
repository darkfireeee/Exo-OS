//! # arch/x86_64/smp/hotplug.rs — CPU Hotplug (online/offline)
//!
//! Allows bringing CPUs online or offline dynamically.
//! Used for power management and SMP migrations.
//!
//! ## Offline Sequence
//! 1. Migrate all threads from the CPU to other CPUs
//! 2. Send IPI_CPU_HOTPLUG to the target CPU
//! 3. Target CPU enters a halt loop and declares itself offline
//! 4. BSP waits for confirmation in `CPU_ONLINE_MASK`
//!
//! ## Online Sequence
//! 1. Send INIT + SIPI if the CPU is cold
//! 2. (Alternative) Wake up from the halt loop via IPI wakeup
//!    if the CPU was only in shallow sleep

use crate::arch::x86_64::cpu::topology::MAX_CPUS;
use core::sync::atomic::{AtomicU64, Ordering};

// ── Online CPU Mask ──────────────────────────────────────────────────────────

/// Number of u64 words required for the online bitmask.
const ONLINE_MASK_WORDS: usize = MAX_CPUS.div_ceil(64);

/// Bitmask of online CPUs — bit N = CPU N online.
/// AtomicU64 array: supports up to MAX_CPUS CPUs.
/// [0] bit 0 = BSP always online (initial).
static CPU_ONLINE_MASK: [AtomicU64; ONLINE_MASK_WORDS] = [
    AtomicU64::new(1), // bit 0 = BSP
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Compile-time assertion: array correctly sized.
const _: () = assert!(
    ONLINE_MASK_WORDS == MAX_CPUS.div_ceil(64),
    "CPU_ONLINE_MASK mal dimensionné pour MAX_CPUS"
);

/// Marks a CPU as offline
#[inline]
pub fn set_cpu_offline(cpu_id: u32) {
    let id = cpu_id as usize;
    if id >= MAX_CPUS {
        return;
    }
    let word = id / 64;
    let bit = id % 64;
    CPU_ONLINE_MASK[word].fetch_and(!(1u64 << bit), Ordering::AcqRel);
}

// ── Online / Offline Transition ───────────────────────────────────────────────

/// Hotplug handler called by target AP upon receiving the IPI
///
/// The AP declares itself offline and enters a halt loop.
/// It can be woken up later by an IPI wakeup.
pub fn hotplug_cpu_halt(cpu_id: u32) -> ! {
    // Mask all local interrupts except IPI wakeup
    // SAFETY: interrupt disabling on this CPU before halt
    unsafe {
        core::arch::asm!("cli", options(nostack, nomem));
    }

    set_cpu_offline(cpu_id);

    // Halt loop (reactivatable via IPI wakeup + STI in the handler)
    loop {
        // SAFETY: safe halt — only exit = NMI or IPI wakeup (if pre-halt STI)
        unsafe {
            core::arch::asm!("sti\n\thlt\n\tcli", options(nostack, nomem));
        }
    }
}

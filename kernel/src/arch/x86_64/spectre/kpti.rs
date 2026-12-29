//! # arch/x86_64/spectre/kpti.rs — Kernel Page-Table Isolation
//!
//! KPTI isolates kernel/user page tables to mitigate Meltdown:
//! - Kernel uses `cr3_kernel` (full access)
//! - Userspace uses `cr3_user` (only mapped syscall/exception stubs)
//!
//! ## Implementation
//! CR3 switching is performed in `switch_asm.s` (between register PUSH/POP).
//! This module holds the global state, and which tables each processor has now.

use crate::arch::x86_64::smp::percpu;
use crate::arch::x86_64::smp::percpu::MAX_CPUS;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ── Global KPTI State ─────────────────────────────────────────────────────────

#[link_section = ".data.settled"]
static KPTI_ENABLED: AtomicBool = AtomicBool::new(false);

/// Returns `true` if KPTI is enabled on this system
pub fn kpti_enabled() -> bool {
    KPTI_ENABLED.load(Ordering::Relaxed)
}

// ── PCID Bits ─────────────────────────────────────────────────────────────────

const CR3_PCID_MASK: u64 = 0xFFF;

// ── Per-CPU CR3 — FIX-KPTI-01: replaces the two global AtomicU64s ────────────
//
// BEFORE (BUG):
//   static CURRENT_CR3_KERNEL: AtomicU64 = AtomicU64::new(0); // single one for all
//   static CURRENT_CR3_USER:   AtomicU64 = AtomicU64::new(0); // single one for all
//
// AFTER: one 128-byte slot per CPU → no false sharing, no SMP race.

#[repr(C, align(128))]
struct Cr3Slot {
    kernel: AtomicU64,
    user: AtomicU64,
    _pad: [u8; 112],
}

impl Cr3Slot {
    const fn new() -> Self {
        Self {
            kernel: AtomicU64::new(0),
            user: AtomicU64::new(0),
            _pad: [0u8; 112],
        }
    }
}

unsafe impl Sync for Cr3Slot {}

static CR3_PER_CPU: [Cr3Slot; MAX_CPUS] = [const { Cr3Slot::new() }; MAX_CPUS];

#[inline(always)]
fn current_cpu_slot() -> &'static Cr3Slot {
    let cpu_id = percpu::current_cpu_id() as usize;
    &CR3_PER_CPU[cpu_id.min(MAX_CPUS - 1)]
}

/// Records the pair (cr3_kernel, cr3_user) for the current thread on THIS CPU.
/// Must be called after each context switch (FIX-KPTI-01).
pub fn set_current_cr3(cr3_kernel: u64, cr3_user: u64) {
    if !kpti_enabled() {
        percpu::set_kpti_cr3_slots(0, 0);
        return;
    }
    let slot = current_cpu_slot();
    slot.kernel.store(cr3_kernel, Ordering::Release);
    slot.user.store(cr3_user, Ordering::Release);
    percpu::set_kpti_cr3_slots(cr3_kernel & !CR3_PCID_MASK, cr3_user & !CR3_PCID_MASK);

    // SAFETY: the table of the process and the one of this thread, or 0 for a thread of the kernel.
    unsafe {
        crate::memory::virt::page_table::kpti_split::sync_user_region_to_shadow(
            crate::memory::core::PhysAddr::new(cr3_kernel & !CR3_PCID_MASK),
            crate::memory::core::PhysAddr::new(cr3_user & !CR3_PCID_MASK),
        );
    }
}

/// Returns user CR3 (shadow KPTI) currently published for THIS CPU, i.e.
/// the one on which current thread actually executes in Ring 3.
///
/// Used as source of truth by fault synchronization when TCB
/// does not (yet) carry its `kpti_user_cr3` — e.g. PID 1 created by handoff.
#[inline]
pub fn current_user_cr3() -> u64 {
    current_cpu_slot().user.load(Ordering::Acquire) & !CR3_PCID_MASK
}

// ── Initialization ────────────────────────────────────────────────────────────

/// Enables KPTI (called from `apply_mitigations_bsp()`)
pub fn init_kpti() {
    let features = super::super::cpu::features::cpu_features();

    // Enable SMEP if available (prevents kernel from executing user code)
    if features.has_smep() {
        let mut cr4: u64;
        // SAFETY: read CR4
        unsafe {
            core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nostack, nomem));
        }
        cr4 |= 1 << 20; // SMEP
                        // SAFETY: write CR4 — enable SMEP
        unsafe {
            core::arch::asm!("mov cr4, {}", in(reg) cr4, options(nostack, nomem));
        }
    }

    // Enable SMAP if available (prevents kernel from accessing user data without STAC/CLAC)
    if features.has_smap() {
        let mut cr4: u64;
        // SAFETY: read CR4
        unsafe {
            core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nostack, nomem));
        }
        cr4 |= 1 << 21; // SMAP
                        // SAFETY: write CR4 — enable SMAP
        unsafe {
            core::arch::asm!("mov cr4, {}", in(reg) cr4, options(nostack, nomem));
        }
    }

    KPTI_ENABLED.store(true, Ordering::Release);
    share_entry_area();
}

/// Tells the tables of the programs what this processor needs to enter the kernel. Without KPTI, programs have
/// all of the kernel in their tables, without the right to use it.
pub fn share_entry_area() {
    if !kpti_enabled() {
        return;
    }
    let cpu_id = percpu::current_cpu_id() as usize;
    // SAFETY: ring 0, on the processor itself; processors start one after the other.
    if unsafe { crate::memory::virt::page_table::kpti_split::share_entry_area(cpu_id) }.is_err() {
        crate::arch::x86_64::terminal::debug_write(b"KPTI: the entry area of this processor cannot be made\n");
        crate::arch::x86_64::halt_cpu();
    }
}

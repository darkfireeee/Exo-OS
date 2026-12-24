//! # arch/x86_64/smp/ready.rs — Which processors may run programs
//!
//! Only those that protect the kernel as the first one does. A firmware or a processor that is not
//! like the others must not open a door that is closed elsewhere.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::percpu::{self, MAX_CPUS};
use crate::arch::x86_64::cpu::msr;
use crate::arch::x86_64::read_cr4;
use crate::arch::x86_64::terminal::debug_write;

/// System calls, long mode, no-execute pages.
const EFER_KEPT: u64 = 1 | 1 << 8 | 1 << 11;

static EXPECTED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static IS_READY: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// What protects the kernel from the programs that run on this processor, and the kinds of memory.
fn protections() -> [u64; 4] {
    // Write protection also applies to the kernel.
    const CR0_WP: u64 = 1 << 16;
    let cr0: u64;
    // SAFETY: ring 0; these registers exist on every x86_64 processor, and are only read.
    unsafe {
        core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nostack, nomem, preserves_flags));
        [cr0 & CR0_WP, read_cr4(), msr::read_msr(msr::MSR_IA32_EFER) & EFER_KEPT, msr::read_msr(msr::MSR_IA32_PAT)]
    }
}

/// The first processor says what the others must have.
pub fn remember_first() {
    for (expected, value) in EXPECTED.iter().zip(protections()) {
        expected.store(value, Ordering::Release);
    }
    IS_READY[0].store(true, Ordering::Release);
}

/// The calling processor says that it can run programs. Returns false if it must not.
pub fn check_in() -> bool {
    let is_same = EXPECTED.iter().zip(protections()).all(|(expected, value)| expected.load(Ordering::Acquire) == value);
    if is_same {
        IS_READY[percpu::current_cpu_id() as usize].store(true, Ordering::Release);
    } else {
        debug_write(b"smp: a processor lacks protections of the first one, it runs no program\n");
    }
    is_same
}

/// True if programs may run on `cpu`.
pub fn is_ready(cpu: u32) -> bool {
    IS_READY.get(cpu as usize).is_some_and(|ready| ready.load(Ordering::Acquire))
}

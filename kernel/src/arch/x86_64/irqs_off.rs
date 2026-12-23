//! # arch/x86_64/irqs_off.rs
//!
//! Interrupts off for the length of a block.

#[cfg(not(all(test, not(target_os = "none"))))]
use super::{disable_interrupts, read_rflags};

/// Critical section: disables interrupts and returns previous RFLAGS state
#[must_use]
#[inline(always)]
#[cfg(all(test, not(target_os = "none")))]
fn irq_save() -> u64 {
    0
}

/// Critical section: disables interrupts and returns previous RFLAGS state
#[must_use]
#[inline(always)]
#[cfg(not(all(test, not(target_os = "none"))))]
fn irq_save() -> u64 {
    let flags = read_rflags();
    disable_interrupts();
    flags
}

/// Restores interrupt state from saved RFLAGS
#[inline(always)]
#[cfg(all(test, not(target_os = "none")))]
fn irq_restore(_flags: u64) {}

/// Restores interrupt state from saved RFLAGS
#[inline(always)]
#[cfg(not(all(test, not(target_os = "none"))))]
fn irq_restore(flags: u64) {
    // SAFETY: restoring previously saved RFLAGS state — safe
    unsafe {
        core::arch::asm!(
            "push {flags}",
            "popfq",
            flags = in(reg) flags,
            options(nostack)
        );
    }
}

/// Interrupts are off while this value lives; then they are as before.
///
/// `irq_save` and `irq_restore` are private: seven callers kept the flags of `irq_save` in a `_irq`
/// variable as if it were a guard, and left interrupts off for good.
#[must_use]
pub struct IrqsOff(u64);

/// Turns interrupts off until the returned value is dropped.
#[inline(always)]
pub fn irqs_off() -> IrqsOff {
    IrqsOff(irq_save())
}

impl Drop for IrqsOff {
    #[inline(always)]
    fn drop(&mut self) {
        irq_restore(self.0);
    }
}

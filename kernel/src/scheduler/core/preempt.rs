// kernel/src/scheduler/core/preempt.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// RAII PREEMPTION — PreemptGuard (Exo-OS Scheduler · Layer 1)
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE PREEMPT-01 (DOC3): Never call preempt_disable/enable directly.
//   Always use PreemptGuard to guarantee re-enabling via Drop.
//   Reason: an exception between disable and enable would corrupt the
//   preemption counter and cause a deadlock or scheduler crash.
//
// RULE NO-ALLOC ZONE: this file must never allocate heap memory.
// RULE UNSAFE: all unsafe blocks documented by // SAFETY:
// ═══════════════════════════════════════════════════════════════════════════════

use core::marker::PhantomData;

/// Maximum number of supported CPUs.
/// CORR-27: must be >= SSR_MAX_CORES_LAYOUT (256) — mandatory Phase 0.
pub const MAX_CPUS: usize = 256;

// ─────────────────────────────────────────────────────────────────────────────
// Per-CPU preemption counter
//
// `gs:[0x30]`: 0 if the thread may give its place, else how many guards are alive. Only its own processor
// changes it, and an interrupt leaves it as it was: one instruction without `lock` is enough.
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
std::thread_local!(static DEPTH: ::core::cell::Cell<i32> = const { ::core::cell::Cell::new(0) });

/// Disables preemption for the current CPU (increments counter).
/// PRIVATE — use PreemptGuard.
#[inline(always)]
fn preempt_disable_raw() {
    #[cfg(test)]
    DEPTH.set(DEPTH.get() + 1);
    #[cfg(not(test))]
    // SAFETY: GS points to the area of this processor. The compiler moves nothing across it.
    unsafe {
        core::arch::asm!("add dword ptr gs:[0x30], 1", options(nostack));
    }
}

/// Re-enables preemption for the current CPU (decrements counter).
/// PRIVATE — use PreemptGuard::drop.
#[inline(always)]
fn preempt_enable_raw() {
    #[cfg(test)]
    DEPTH.set(DEPTH.get() - 1);
    #[cfg(not(test))]
    // SAFETY: as above.
    unsafe {
        core::arch::asm!("sub dword ptr gs:[0x30], 1", options(nostack));
    }
    debug_assert!(depth() >= 0, "preempt_enable: déséquilibre disable/enable");
}

#[inline(always)]
fn depth() -> i32 {
    #[cfg(test)]
    {
        DEPTH.get()
    }
    #[cfg(not(test))]
    {
        let depth: i32;
        // SAFETY: GS points to the area of this processor.
        unsafe { core::arch::asm!("mov {:e}, gs:[0x30]", out(reg) depth, options(nostack, preserves_flags, readonly)) };
        depth
    }
}

/// Puts back what it was when the work that is given up began: its guards will never be dropped.
///
/// # Safety
/// Nothing of this work will run any more.
pub unsafe fn set_depth(depth: i32) {
    #[cfg(test)]
    DEPTH.set(depth);
    #[cfg(not(test))]
    // SAFETY: GS points to the area of this processor.
    unsafe {
        core::arch::asm!("mov dword ptr gs:[0x30], {:e}", in(reg) depth, options(nostack, preserves_flags));
    }
}

/// Returns `true` if preemption is disabled on the current CPU.
#[inline(always)]
pub fn is_preempt_disabled() -> bool {
    depth() > 0
}

// ─────────────────────────────────────────────────────────────────────────────
// PreemptGuard — Mandatory RAII
// ─────────────────────────────────────────────────────────────────────────────

/// Disables preemption for the lifetime of this guard.
///
/// # Example
/// ```rust,ignore
/// {
///     let _guard = PreemptGuard::new();  // preemption disabled
///     // ... critical section relative to the scheduler ...
///     // Automatic drop -> preemption re-enabled
/// }
/// ```
///
/// # Usage rules
/// - NEVER store a `PreemptGuard` in a persistent struct field.`
/// - NEVER transfer a `PreemptGuard` across threads (not `Send`).
/// - **Minimal** duration: just enough to protect the critical section.
/// - FORBIDDEN to call functions that may sleep inside.
pub struct PreemptGuard {
    /// PhantomData *mut () makes this type !Send and !Sync.
    _phantom: PhantomData<*mut ()>,
}

impl Default for PreemptGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl PreemptGuard {
    /// Disables preemption and returns an RAII guard.
    #[inline(always)]
    #[must_use = "PreemptGuard doit être stocké dans une variable locale pour avoir un effet"]
    pub fn new() -> Self {
        preempt_disable_raw();
        Self {
            _phantom: PhantomData,
        }
    }

    /// Checks if preemption is currently disabled on this CPU.
    #[inline(always)]
    pub fn is_preempted_disabled() -> bool {
        is_preempt_disabled()
    }

    /// Returns current nesting depth (debug).
    #[inline(always)]
    pub fn depth() -> i32 {
        depth()
    }
}

impl Drop for PreemptGuard {
    #[inline(always)]
    fn drop(&mut self) {
        preempt_enable_raw();
    }
}

// PreemptGuard is !Send (PhantomData<*mut ()>), implicit !Sync.
// Intentional lack of Send/Sync impl.

// ─────────────────────────────────────────────────────────────────────────────
// IrqGuard — disables interrupts + preemption (IRQ-safe sections)
// ─────────────────────────────────────────────────────────────────────────────

/// Disables hardware IRQs AND preemption.
/// Used for IRQ-safe spinlocks (scheduler tick, IPI handlers).
pub struct IrqGuard {
    /// Saved RFLAGS (IF bit).
    rflags: u64,
    _phantom: PhantomData<*mut ()>,
}

impl Default for IrqGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl IrqGuard {
    /// Saves RFLAGS, clears IRQs, disables preemption.
    #[inline(always)]
    #[must_use]
    pub fn new() -> Self {
        let rflags = crate::arch::x86_64::save_and_cli();

        preempt_disable_raw();
        Self {
            rflags,
            _phantom: PhantomData,
        }
    }

    /// Releases preemption depth while keeping IRQs disabled.
    ///
    /// Context switch cannot keep an RAII guard alive across the
    /// stack switch: its Drop would run in the old context when
    /// this thread is rescheduled. This helper covers the scheduler case:
    /// selection under disabled preemption, then ASM jump with IF=0 and
    /// preemption counter already restored.
    #[inline(always)]
    pub fn release_keep_irqs_disabled(self) -> u64 {
        let rflags = self.rflags;
        preempt_enable_raw();
        core::mem::forget(self);
        rflags
    }

    /// Restores IRQ state captured by `release_keep_irqs_disabled`.
    ///
    /// # Safety
    /// `rflags` must originate from an `IrqGuard` acquired on this CPU.
    #[inline(always)]
    pub unsafe fn restore_irq_flags(rflags: u64) {
        crate::arch::x86_64::restore_if_enabled(rflags);
    }
}

impl Drop for IrqGuard {
    #[inline(always)]
    fn drop(&mut self) {
        preempt_enable_raw();
        // SAFETY: restores IF saved in `IrqGuard::new()` on this CPU.
        unsafe {
            crate::arch::x86_64::restore_if_enabled(self.rflags);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Consistency assertions (verified in debug mode)
// ─────────────────────────────────────────────────────────────────────────────

/// Panics if preemption is not disabled on current CPU.
/// Used to verify invariants in the scheduler.
#[inline(always)]
pub fn assert_preempt_disabled() {
    assert!(
        PreemptGuard::is_preempted_disabled(),
        "Assertion préemption désactivée : ÉCHEC — appel hors section protégée"
    );
}

/// Panics if preemption is disabled (to verify sleep is allowed).
#[inline(always)]
pub fn assert_preempt_enabled() {
    assert!(
        !PreemptGuard::is_preempted_disabled(),
        "Assertion préemption activée : ÉCHEC — can_sleep() hors section dormable"
    );
}

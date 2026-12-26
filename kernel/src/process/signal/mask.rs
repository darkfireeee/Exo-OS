// kernel/src/process/signal/mask.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// POSIX signal mask (sigprocmask, pthread_sigmask) — Exo-OS Layer 1.5
// ═══════════════════════════════════════════════════════════════════════════════
//
// The signal mask is a 64-bit bitmap per thread.
// Bit i = signal (i+1) is blocked.
// SIGKILL (bit 8) and SIGSTOP (bit 18) cannot be blocked: ignored.

use super::default::Signal;
use crate::scheduler::core::task::ThreadControlBlock;
use core::sync::atomic::Ordering;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Unblockable signals: SIGKILL (9) and SIGSTOP (19).
/// Bit i corresponds to signal (i+1).
/// SIGKILL = bit 8, SIGSTOP = bit 18.
const NON_BLOCKABLE: u64 =
    (1u64 << (Signal::SIGKILL as u8 - 1)) | (1u64 << (Signal::SIGSTOP as u8 - 1));
const _: () = assert!(
    NON_BLOCKABLE & (1u64 << (Signal::SIGKILL as u8 - 1)) != 0,
    "[ASSERT-SIG01] SIGKILL missing from NON_BLOCKABLE"
);
const _: () = assert!(
    NON_BLOCKABLE & (1u64 << (Signal::SIGSTOP as u8 - 1)) != 0,
    "[ASSERT-SIG02] SIGSTOP missing from NON_BLOCKABLE"
);
const VALID_SIGNAL_MASK: u64 = (1u64 << Signal::SIGRTMAX) - 1;

// ─────────────────────────────────────────────────────────────────────────────
// SigMask — pure value (not atomic)
// ─────────────────────────────────────────────────────────────────────────────

/// Non-atomic signal mask (pure value for local use).
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct SigMask(pub u64);

impl SigMask {
    #[cfg(test)]
    pub const EMPTY: Self = Self(0);
    pub const FULL: Self = Self(VALID_SIGNAL_MASK & !NON_BLOCKABLE);

    #[cfg(test)]
    #[inline(always)]
    pub fn set(&mut self, sig: u8) {
        if sig == 0 || sig > Signal::SIGRTMAX {
            return;
        }
        self.0 |= 1u64 << (sig - 1);
        self.0 &= !NON_BLOCKABLE;
    }

    #[cfg(test)]
    #[inline(always)]
    pub fn is_set(&self, sig: u8) -> bool {
        if sig == 0 || sig > Signal::SIGRTMAX {
            return false;
        }
        self.0 & (1u64 << (sig - 1)) != 0
    }
}

impl From<u64> for SigMask {
    fn from(v: u64) -> Self {
        SigMask(v & VALID_SIGNAL_MASK & !NON_BLOCKABLE)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// sigprocmask / pthread_sigmask
// ─────────────────────────────────────────────────────────────────────────────

/// Resets POSIX handlers to SIG_DFL during execve.
/// Called exclusively from lifecycle/exec.rs.
///
/// Policy:
/// - All user handlers → SIG_DFL.
/// - Ignored signals (SIG_IGN) remain ignored.
/// - The signal mask is preserved.
pub fn reset_signals_on_exec(tcb: &ThreadControlBlock) {
    // Acquire pointer to PCB to reset handler table.
    // The PCB contains the `sig_handlers: SpinLock<SigHandlerTable>` field.

    use crate::process::core::pid::Pid;
    use crate::process::core::registry::PROCESS_REGISTRY;

    let pid = Pid(tcb.pid.0);
    if let Some(pcb) = PROCESS_REGISTRY.find_by_pid(pid) {
        let mut handlers = pcb.sig_handlers.lock();
        handlers.reset_on_exec();
    }
    // The signal mask is preserved by POSIX (unless SA_RESETHAND).
}

/// Blocks all signals except SIGKILL and SIGSTOP (LAC-08 / PROC-03).
///
/// Called at the start of do_execve() **before** ELF loading to avoid
/// the PROC-03 race: a signal delivered between load_elf() and reset_signals_on_exec()
/// would invoke the old handler in a partially
/// replaced address space → undefined behavior / potential exploit.
///
/// The calling mask is restored by do_execve() after resetting handlers and
/// purging pending queues from the old image.
pub fn block_all_except_kill(tcb: &ThreadControlBlock) {
    // SigMask::FULL = all signals except SIGKILL (9) and SIGSTOP (19).
    // NON_BLOCKABLE is already masked in SigMask::FULL.
    tcb.signal_mask.store(SigMask::FULL.0, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::{SigMask, Signal, VALID_SIGNAL_MASK};

    #[test]
    fn full_mask_keeps_only_valid_signals() {
        assert_eq!(SigMask::FULL.0 & !VALID_SIGNAL_MASK, 0);
        assert!(!SigMask::FULL.is_set(Signal::SIGKILL as u8));
        assert!(!SigMask::FULL.is_set(Signal::SIGSTOP as u8));
        assert!(SigMask::FULL.is_set(Signal::SIGRTMAX));
    }

    #[test]
    fn signal_64_is_not_representable() {
        let mut mask = SigMask::EMPTY;

        mask.set(64);

        assert_eq!(mask.0, 0);
        assert!(!mask.is_set(64));
    }
}

//! # security/zero_trust/verify.rs — May this process make this call?
//!
//! Asked before each system call: what the process has promised (`exo_pledge`), what its sandbox takes away, whether it is in
//! quarantine (`process_state.rs`). A refusal is always written in the journal, and told to `exo_shield`.
//!
//! What the call then touches is checked where it is: files by their levels and tokens (`syscall/fs_bridge/rights.rs`,
//! `capability/files.rs`), messages by who speaks to whom (`ipc_policy.rs`), devices by who has claimed them (`drivers/`).

use super::process_state::{all_restrictions, is_distrusted, process_restrictions, syscall_restriction_mask};
use crate::security::{audit, shield_feed};
use crate::syscall::numbers;

/// The process may not make this call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused;

/// True if [`verify_syscall`] allows every call of this process: it has no restriction, and is not distrusted. True for
/// nearly all of them.
#[inline(always)]
pub fn may_call_anything(pid: u32) -> bool {
    all_restrictions(pid) == 0 && !is_distrusted(pid)
}

/// Checks one call of the process `pid`. A refusal is written down.
pub fn verify_syscall(pid: u32, tid: u32, syscall_no: u64) -> Result<(), Refused> {
    // A process can always end. Refused in quarantine, it spun in user mode for ever, and its parent never got its status.
    if matches!(syscall_no, numbers::SYS_EXIT | numbers::SYS_EXIT_GROUP) {
        return Ok(());
    }
    if !is_distrusted(pid) && process_restrictions(pid) & syscall_restriction_mask(syscall_no) == 0 {
        return Ok(());
    }
    audit::log_security_violation(pid, tid, 0, 1, syscall_no.to_le_bytes());
    shield_feed::push_event(pid, shield_feed::event_type::SYSCALL, shield_feed::severity::HIGH, REFUSED_CALL, syscall_no, 0);
    Err(Refused)
}

/// What `exo_shield` reads for a call that was refused.
const REFUSED_CALL: u32 = 8;

#[cfg(test)]
mod tests {
    use super::super::context::restriction_flags;
    use super::super::process_state::{quarantine_process, record_pledge_restrictions, release_process_quarantine, restrict_process};
    use super::*;
    use crate::syscall::numbers::{SYS_FORK, SYS_READ};

    /// A process that may not `fork` is refused `fork`, and nothing else. One without restriction does what it wants.
    #[test]
    fn syscall_restriction_is_enforced() {
        assert!(restrict_process(860, restriction_flags::NO_FORK));
        assert_eq!(verify_syscall(860, 860, SYS_FORK), Err(Refused));
        assert_eq!(verify_syscall(860, 860, SYS_READ), Ok(()));
        assert_eq!(verify_syscall(861, 861, SYS_FORK), Ok(()));

        // The short answer never allows what the long one refuses.
        for pid in 900..940u32 {
            match pid % 5 {
                0 => {}
                1 => assert!(restrict_process(pid, 1 << (pid % 12))),
                2 => assert!(quarantine_process(pid)),
                3 => assert!(record_pledge_restrictions(pid, restriction_flags::NO_FORK) && quarantine_process(pid) && release_process_quarantine(pid)),
                _ => assert!(quarantine_process(pid) && release_process_quarantine(pid)),
            }
            let is_free = (0..600).all(|nr| verify_syscall(pid, pid, nr).is_ok());
            assert!(!may_call_anything(pid) || is_free, "process {pid}");
            assert_eq!(may_call_anything(pid), pid % 5 == 0 || pid % 5 == 4, "process {pid}");
        }
    }

    /// Whatever the call, a process in quarantine only ends.
    #[test]
    fn a_process_in_quarantine_only_ends() {
        assert!(quarantine_process(941));
        let allowed: alloc::vec::Vec<u64> = (0..600).filter(|&nr| verify_syscall(941, 941, nr).is_ok()).collect();
        assert_eq!(allowed, [numbers::SYS_EXIT, numbers::SYS_EXIT_GROUP]);
    }
}

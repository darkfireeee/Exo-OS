// kernel/src/security/audit/syscall_audit.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Syscall Audit — Integration of audit log into syscall dispatch
// ═══════════════════════════════════════════════════════════════════════════════
//
// Architecture:
//   • Called by SYSCALL/SYSENTER handler, before and after execution
//   • `audit_syscall_entry`: decides if call must be logged/blocked
//   • `audit_syscall_exit`: completes record with result
//   • The dispatcher keeps the `AuditedCall` of the entry, and gives it back at the exit
//
// RULE SAU-01: audit_syscall_entry/exit must not trigger recursive syscall
//              (no FS access, no network).
// RULE SAU-02: If audit returns AuditVerdict::Kill, thread is killed IMMEDIATELY.
// RULE SAU-03: Kernel private syscalls (nr > MAX_USER_SYSCALL) not audited here.
// ═══════════════════════════════════════════════════════════════════════════════

use super::logger::{log_event, log_security_violation, AuditCategory, AuditOutcome};
use super::rules::{evaluate_global, RuleAction};
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Audit verdict
// ─────────────────────────────────────────────────────────────────────────────

/// Verdict returned by `audit_syscall_entry` to syscall dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditVerdict {
    /// Allow execution of syscall.
    Allow,
    /// Block syscall with EPERM.
    DenyEperm,
    /// Block syscall with ENOSYS.
    DenyEnosys,
    /// Kill calling thread.
    Kill,
}

/// A call that comes in, to note how it ends. It stays on the stack of the call: finding it costs nothing, and
/// a call that never comes back (`exit`, a killed thread) leaves nothing behind.
#[derive(Clone, Copy, Debug)]
#[must_use]
pub struct AuditedCall {
    pub pid: u32,
    pub tid: u32,
    pub uid: u16,
    syscall_nr: u32,
    is_noted: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// User syscall bound
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum syscall number accessible to userspace.
const MAX_USER_SYSCALL: u32 = crate::syscall::numbers::SYSCALL_TABLE_SIZE as u32 - 1;

// ─────────────────────────────────────────────────────────────────────────────
// Statistics
// ─────────────────────────────────────────────────────────────────────────────

static ENTRIES_TOTAL: AtomicU64 = AtomicU64::new(0);
static EXITS_TOTAL: AtomicU64 = AtomicU64::new(0);
static DENIALS_TOTAL: AtomicU64 = AtomicU64::new(0);
static KILLS_TOTAL: AtomicU64 = AtomicU64::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Called BEFORE syscall execution.
///
/// Returns the verdict that the dispatcher must follow, and what [`audit_syscall_exit`] needs.
///
/// # Arguments
/// - `syscall_nr`: syscall number
/// - `pid`: caller PID
/// - `tid`: caller Thread ID
/// - `uid`: caller effective UID
///
/// RULE SAU-03: internal kernel syscalls not audited.
pub fn audit_syscall_entry(syscall_nr: u32, pid: u32, tid: u32, uid: u16) -> (AuditVerdict, AuditedCall) {
    let mut call = AuditedCall { pid, tid, uid, syscall_nr, is_noted: false };
    // RULE SAU-03
    if syscall_nr > MAX_USER_SYSCALL {
        return (AuditVerdict::Allow, call);
    }

    ENTRIES_TOTAL.fetch_add(1, Ordering::Relaxed);

    // Evaluate global rules
    let action = evaluate_global(pid, uid as u32, syscall_nr, AuditCategory::Syscall, 0);

    let verdict = match action {
        RuleAction::Skip => AuditVerdict::Allow,
        RuleAction::Log => AuditVerdict::Allow,
        RuleAction::Alert => {
            // Alert and allow
            log_security_violation(
                pid,
                tid,
                uid,
                syscall_nr,
                encode_syscall_data(syscall_nr, "alert"),
            );
            AuditVerdict::Allow
        }
        RuleAction::Deny => {
            DENIALS_TOTAL.fetch_add(1, Ordering::Relaxed);
            log_event(
                AuditCategory::SecurityViolation,
                pid,
                tid,
                uid,
                syscall_nr,
                -1,
                AuditOutcome::Deny,
                encode_syscall_data(syscall_nr, "deny-rule"),
            );
            AuditVerdict::DenyEperm
        }
        RuleAction::Kill => {
            KILLS_TOTAL.fetch_add(1, Ordering::Relaxed);
            log_event(
                AuditCategory::SecurityViolation,
                pid,
                tid,
                uid,
                syscall_nr,
                -1,
                AuditOutcome::Kill,
                encode_syscall_data(syscall_nr, "kill-rule"),
            );
            AuditVerdict::Kill
        }
    };

    if matches!(action, RuleAction::Log | RuleAction::Alert) {
        call.is_noted = true;
        log_event(
            AuditCategory::Syscall,
            pid,
            tid,
            uid,
            syscall_nr,
            0,
            AuditOutcome::Allow,
            encode_syscall_data(syscall_nr, "entry"),
        );
    }

    (verdict, call)
}

/// Called AFTER syscall execution, with its result.
///
/// RULE SAU-01: No recursive syscall in this function.
pub fn audit_syscall_exit(call: &AuditedCall, result: i64) {
    EXITS_TOTAL.fetch_add(1, Ordering::Relaxed);
    if !call.is_noted {
        return;
    }

    let outcome = if result < 0 {
        AuditOutcome::Error
    } else {
        AuditOutcome::Allow
    };

    // Record exit with result
    log_event(
        AuditCategory::Syscall,
        call.pid,
        call.tid,
        call.uid,
        call.syscall_nr,
        result as i32,
        outcome,
        encode_syscall_data(call.syscall_nr, "exit"),
    );
}

/// Logs a capability denial (called by capability::verify).
pub fn audit_capability_deny(pid: u32, tid: u32, uid: u16, cap_right: u32) {
    let mut data = [0u8; 8];
    data[..4].copy_from_slice(&cap_right.to_le_bytes());
    log_event(
        AuditCategory::Capability,
        pid,
        tid,
        uid,
        0,
        -1,
        AuditOutcome::Deny,
        data,
    );
}

/// Logs a denied file access.
pub fn audit_file_deny(pid: u32, tid: u32, uid: u16, path_hash: u32) {
    let mut data = [0u8; 8];
    data[..4].copy_from_slice(&path_hash.to_le_bytes());
    log_event(
        AuditCategory::FileAccess,
        pid,
        tid,
        uid,
        0,
        -1,
        AuditOutcome::Deny,
        data,
    );
}

/// Encodes context data into 8 bytes.
fn encode_syscall_data(syscall_nr: u32, _tag: &str) -> [u8; 8] {
    let mut d = [0u8; 8];
    d[..4].copy_from_slice(&syscall_nr.to_le_bytes());
    d
}

#[derive(Debug, Clone, Copy)]
pub struct SyscallAuditStats {
    pub entries_total: u64,
    pub exits_total: u64,
    pub denials_total: u64,
    pub kills_total: u64,
}

pub fn syscall_audit_stats() -> SyscallAuditStats {
    SyscallAuditStats {
        entries_total: ENTRIES_TOTAL.load(Ordering::Relaxed),
        exits_total: EXITS_TOTAL.load(Ordering::Relaxed),
        denials_total: DENIALS_TOTAL.load(Ordering::Relaxed),
        kills_total: KILLS_TOTAL.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod fix09_audit_tests {
    extern crate std;
    use super::super::logger::{flush_to_userspace, AuditRecord};
    use super::*;

    /// Many threads in the middle of a call, some with numbers that are equal modulo 1024 (FIX-09).
    #[test]
    fn each_call_ends_under_its_own_name() {
        const CALLS: u32 = 3000;
        const PIDS: u32 = 7_000_000;
        const READ: u32 = 0;
        crate::security::audit::audit_init();
        let calls: std::vec::Vec<_> = (0..CALLS).map(|i| audit_syscall_entry(READ, PIDS + i, i, 1000)).collect();
        for (i, (verdict, call)) in calls.iter().enumerate().rev() {
            assert_eq!(*verdict, AuditVerdict::Allow);
            audit_syscall_exit(call, 100_000 + i as i64);
        }
        let mut log = std::vec![AuditRecord::zeroed(); 65536];
        let size = flush_to_userspace(&mut log);
        let ends = log[..size].iter().filter(|r| (PIDS..PIDS + CALLS).contains(&r.pid) && r.result != 0);
        let seen = ends.map(|r| {
            assert_eq!((r.pid - PIDS, r.result - 100_000), (r.thread_id, r.thread_id as i32));
            r.pid
        });
        assert_eq!(seen.collect::<std::collections::HashSet<_>>().len(), CALLS as usize);
    }

    #[test]
    fn default_audit_rules_deny_ptrace() {
        crate::security::audit::audit_init();
        let (verdict, _) = audit_syscall_entry(
            crate::syscall::numbers::SYS_PTRACE as u32,
            42,
            42,
            1000,
        );
        assert_eq!(verdict, AuditVerdict::DenyEperm);
    }
}

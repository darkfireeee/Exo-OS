// kernel/src/security/audit/mod.rs
//
// Audit module — Security policy audit log
//
// Submodules:
//   • logger        — Event ring buffer, filters, flush to userspace
//   • rules         — 64-entry RuleSet, evaluation by priority
//   • syscall_audit — SYSCALL entry/exit integration, per-thread verdict

pub mod logger;
pub mod rules;
pub mod syscall_audit;

pub use logger::log_security_violation;

pub use rules::{
    add_global_rule, AuditRule,
};

/// Initializes the audit subsystem.
///
/// Installs default rules:
///   - Deny `SYS_PTRACE` by default (FIX-09 / VAR-12, priority 5)
///   - Log all syscalls (priority 128)
///   - Alert on SecurityViolation (covered by RULE AUDIT-02 — always active)
pub fn audit_init() {
    let _ = add_global_rule(AuditRule::new_deny_syscall(
        crate::syscall::numbers::SYS_PTRACE as u32,
    ));
    let _ = add_global_rule(AuditRule::new_log_all());
}

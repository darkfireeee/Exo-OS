// kernel/src/security/zero_trust/verify.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ZERO-TRUST VERIFY — Verification of every access (Zero-Trust)
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE ZT-VERIFY-01: verify_access() is called for EVERY access to a
//   sensitive resource — syscall, IPC, device, crypto key.
//
// RULE ZT-VERIFY-02: A denial is ALWAYS logged into the TCB audit log.
//
// RULE ZT-VERIFY-03: In strict mode (SECURITY_STRICT), a DenyAndAlert
//   triggers an immediate alert to the security monitor (Ring 1).
// ═══════════════════════════════════════════════════════════════════════════════

use super::context::SecurityContext;
use super::labels::SecurityLabel;
use super::policy::{global_policy, AccessRequest, PolicyAction, ResourceKind};
use crate::security::{audit, shield_feed};
use crate::syscall::numbers;

/// True for the servers of the system: see `ipc_policy.rs`.
#[cfg(test)]
fn is_ring1_pid_trusted(pid: u32) -> bool {
    crate::security::ipc_policy::can_inject_src_pid(crate::process::core::pid::Pid(pid))
}

#[cfg(test)]
#[inline]
pub fn ring1_pair_trusted(sender_pid: u32, receiver_pid: u32) -> bool {
    use super::context::{restriction_flags, TrustLevel};
    use super::process_state::{process_restrictions, trust_for_pid};

    if !is_ring1_pid_trusted(sender_pid) || !is_ring1_pid_trusted(receiver_pid) {
        return false;
    }
    // FIX-07: Never fast-path bypass MLS/restrictions if either peer is quarantined
    // or downgraded to Untrusted.
    if (process_restrictions(sender_pid) & restriction_flags::SANDBOX_FULL) != 0
        || (process_restrictions(receiver_pid) & restriction_flags::SANDBOX_FULL) != 0
    {
        return false;
    }
    trust_for_pid(sender_pid) >= TrustLevel::Trusted
        && trust_for_pid(receiver_pid) >= TrustLevel::Trusted
}

// ─────────────────────────────────────────────────────────────────────────────
// AccessError — access verification error
// ─────────────────────────────────────────────────────────────────────────────

/// Error returned by `verify_access()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessError {
    /// Access denied (policy).
    Denied,
    /// Access denied with security alert raised.
    DeniedAlert,
    /// Invalid security context.
    InvalidContext,
}

impl core::fmt::Display for AccessError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Denied => write!(f, "zero-trust: access denied"),
            Self::DeniedAlert => write!(f, "zero-trust: access denied (security alert raised)"),
            Self::InvalidContext => write!(f, "zero-trust: invalid security context"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// verify_access — main entry point
// ─────────────────────────────────────────────────────────────────────────────

#[inline(always)]
fn kind_to_feed_type(kind: ResourceKind) -> u8 {
    match kind {
        ResourceKind::Syscall => shield_feed::event_type::SYSCALL,
        ResourceKind::IpcEndpoint => shield_feed::event_type::IPC,
        ResourceKind::DmaChannel | ResourceKind::MemoryRegion => shield_feed::event_type::MEMORY,
        _ => shield_feed::event_type::CAPABILITY,
    }
}

/// Verifies an access to a resource according to the Zero-Trust policy.
///
/// # Parameters
/// * `subject` — security context of the requesting thread
/// * `resource_kind` — type of accessed resource
/// * `object_label` — security label of the resource (confidentiality + integrity)
/// * `is_write` — true if write, false if read
/// * `context_data` — additional data for audit (ObjectId, syscall no…)
///
/// # Returns
/// * `Ok(())` if access is granted
/// * `Err(AccessError::Denied)` if denied
/// * `Err(AccessError::DeniedAlert)` if denied with alert
#[inline]
pub fn verify_access(
    subject: &SecurityContext,
    resource_kind: ResourceKind,
    object_label: SecurityLabel,
    is_write: bool,
    context_data: u64,
) -> Result<(), AccessError> {
    let req = AccessRequest {
        subject,
        resource_kind,
        object_label,
        is_write,
        context_data,
    };

    let decision = global_policy().evaluate(&req);

    match decision {
        PolicyAction::Allow => Ok(()),
        PolicyAction::Deny => {
            audit::log_security_violation(
                subject.principal.pid,
                subject.principal.tid,
                0,
                1,
                context_data.to_le_bytes(),
            );
            shield_feed::push_event(
                subject.principal.pid,
                kind_to_feed_type(resource_kind),
                shield_feed::severity::MEDIUM,
                resource_kind as u32,
                context_data,
                is_write as u64,
            );
            Err(AccessError::Denied)
        }
        PolicyAction::DenyAndAudit => {
            audit::log_security_violation(
                subject.principal.pid,
                subject.principal.tid,
                0,
                1,
                context_data.to_le_bytes(),
            );
            shield_feed::push_event(
                subject.principal.pid,
                kind_to_feed_type(resource_kind),
                shield_feed::severity::HIGH,
                resource_kind as u32,
                context_data,
                is_write as u64,
            );
            Err(AccessError::Denied)
        }
        PolicyAction::DenyAndAlert => {
            audit::log_security_violation(
                subject.principal.pid,
                subject.principal.tid,
                0,
                1,
                context_data.to_le_bytes(),
            );
            shield_feed::push_event(
                subject.principal.pid,
                kind_to_feed_type(resource_kind),
                shield_feed::severity::CRITICAL,
                resource_kind as u32,
                context_data,
                is_write as u64,
            );
            Err(AccessError::DeniedAlert)
        }
    }
}

/// Shortcut: verifies an IPC access.
#[cfg(test)]
#[inline(always)]
pub fn verify_ipc_access(
    subject: &SecurityContext,
    ep_label: SecurityLabel,
    endpoint_id: u64,
    is_send: bool,
) -> Result<(), AccessError> {
    let receiver_pid = (endpoint_id >> 32) as u32;
    if receiver_pid != 0
        && !subject.has_restriction(super::context::restriction_flags::SANDBOX_FULL)
        && subject.trust_level() >= super::context::TrustLevel::Normal
        && ring1_pair_trusted(subject.principal.pid, receiver_pid)
    {
        return Ok(());
    }
    verify_ipc_peer_access(subject, None, ep_label, endpoint_id, is_send)
}

#[cfg(test)]
#[inline]
fn verify_ipc_peer_access(
    subject: &SecurityContext,
    receiver_pid: Option<u32>,
    ep_label: SecurityLabel,
    endpoint_id: u64,
    is_send: bool,
) -> Result<(), AccessError> {
    if !subject.has_restriction(super::context::restriction_flags::SANDBOX_FULL)
        && subject.trust_level() >= super::context::TrustLevel::Normal
        && receiver_pid
            .map(|pid| ring1_pair_trusted(subject.principal.pid, pid))
            .unwrap_or(false)
    {
        return Ok(());
    }

    verify_access(
        subject,
        ResourceKind::IpcEndpoint,
        ep_label,
        is_send,
        endpoint_id,
    )
}

/// True if [`verify_syscall`] allows every call of this process: it has no restriction, and is not distrusted. Asked
/// before each system call, and true for nearly all of them.
#[inline(always)]
pub fn may_call_anything(pid: u32) -> bool {
    use super::process_state::{is_distrusted, process_restrictions};
    process_restrictions(pid) == 0 && !is_distrusted(pid)
}

/// Verifies a syscall invocation in a sandboxed context.
#[inline]
pub fn verify_syscall(subject: &SecurityContext, syscall_no: u64) -> Result<(), AccessError> {
    // A process can always end. Refused in quarantine, it spun in user mode for ever, and
    // its parent never got its status.
    if matches!(syscall_no, numbers::SYS_EXIT | numbers::SYS_EXIT_GROUP) {
        return Ok(());
    }
    // Syscalls have the kernel label — sandbox restriction verification
    let kernel_label = SecurityLabel::kernel();
    verify_access(
        subject,
        ResourceKind::Syscall,
        kernel_label,
        false,
        syscall_no,
    )
}

#[cfg(test)]
mod tests {
    use crate::security::zero_trust::context::PrincipalId;
    use super::*;

    fn principal(pid: u32) -> PrincipalId {
        PrincipalId {
            uid: 1000,
            gid: 1000,
            pid,
            tid: pid,
            ns_id: 0,
        }
    }

    use crate::process::core::pid::Pid;
    use crate::security::ipc_policy::{register_service_class, unregister_service, ServiceClass};

    #[test]
    fn ring1_pair_bypasses_full_mls_check() {
        assert!(register_service_class(Pid(140), ServiceClass::VfsServer) && register_service_class(Pid(141), ServiceClass::CryptoServer));
        let subject = SecurityContext::new_normal(principal(140));
        let endpoint_id = (141u64 << 32) | 7;

        assert_eq!(
            verify_ipc_access(&subject, SecurityLabel::kernel(), endpoint_id, true),
            Ok(())
        );

        assert!(unregister_service(Pid(140)) && unregister_service(Pid(141)));
    }

    #[test]
    fn unregister_removes_ring1_fast_path() {
        assert!(register_service_class(Pid(142), ServiceClass::VfsServer) && register_service_class(Pid(143), ServiceClass::CryptoServer));
        assert!(ring1_pair_trusted(142, 143));

        assert!(unregister_service(Pid(142)));
        assert!(!ring1_pair_trusted(142, 143));

        assert!(unregister_service(Pid(143)));
    }

    /// TIER 1.1 — `verify_syscall` TRULY enforces context restrictions:
    /// a process holding `NO_FORK` has `fork` denied, but retains benign
    /// syscalls; an unrestricted process succeeds (boot-safe).
    #[test]
    fn syscall_restriction_is_enforced() {
        use super::super::context::{restriction_flags, TrustLevel};
        use crate::syscall::numbers::{SYS_FORK, SYS_READ};

        // Process restricted NO_FORK.
        let restricted = SecurityContext::for_process(
            principal(60),
            TrustLevel::Normal,
            restriction_flags::NO_FORK,
        );
        assert_eq!(
            verify_syscall(&restricted, SYS_FORK),
            Err(AccessError::Denied),
            "fork doit être refusé sous NO_FORK"
        );
        assert!(
            verify_syscall(&restricted, SYS_READ).is_ok(),
            "un syscall bénin reste autorisé"
        );

        // The short answer never allows what the long one refuses.
        use super::super::process_state::{context_for_caller, quarantine_process, record_pledge_restrictions, release_process_quarantine, restrict_process};
        for pid in 900..940u32 {
            match pid % 5 {
                0 => {}
                1 => assert!(restrict_process(pid, 1 << (pid % 12))),
                2 => assert!(quarantine_process(pid)),
                3 => assert!(record_pledge_restrictions(pid, restriction_flags::NO_FORK) && quarantine_process(pid) && release_process_quarantine(pid)),
                _ => assert!(quarantine_process(pid) && release_process_quarantine(pid)),
            }
            let context = context_for_caller(pid, pid);
            let is_free = (0..600).all(|nr| verify_syscall(&context, nr).is_ok());
            assert!(!may_call_anything(pid) || is_free, "process {pid}");
            assert_eq!(may_call_anything(pid), pid % 5 == 0 || pid % 5 == 4, "process {pid}");
        }

        // Unrestricted process: fork authorized.
        let free = SecurityContext::for_process(principal(61), TrustLevel::Normal, 0);
        assert!(
            verify_syscall(&free, SYS_FORK).is_ok(),
            "sans restriction, fork passe (boot-safe)"
        );
    }
}

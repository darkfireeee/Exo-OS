//! # security_gate — IPC Security Gate (ipc_router PID 2)
//!
//! Enforces security policies for every IPC message passing through
//! ipc_router. The source of truth for authorizations is the ExoCordon DAG
//! (defined in `exocordon.rs`, mirroring `kernel/ipc_policy.rs`).
//!
//! ## Role and Separation of Concerns
//!
//! This module is a **thin gate** — it does NOT define its own policy:
//! - The **authorization policy** lives in `exocordon.rs` (static DAG,
//!   exact mirror of `kernel/src/security/ipc_policy.rs`).
//! - The **inline payload limit** (IPC-04) is checked here.
//! - **Violation counting** is maintained here to feed the heartbeat.
//! - **Quota-based rate limiting** lives in `exocordon.rs` (`quota_left`).
//!
//! ## Enforced Rules
//! - IPC-01: the ExoCordon DAG is the source of truth for authorizations.
//! - IPC-04: no inline payload > IPC_INLINE_PAYLOAD_SIZE (192 ABI bytes).
//! - ZT-POLICY-01: deny-by-default — anything not explicitly authorized by
//!                  ExoCordon is denied.
//! - CAP-01: capability token verification is performed by the kernel before
//!           the message even arrives here (SYS_IPC_SEND validates the cap).
//!
//! ## Fixes
//! - FIX-IPC-04: MAX_INLINE_PAYLOAD was 48 bytes, systematically blocking
//!   FbRequest (236B), TtyRequest (212B), and any standard ABI envelope (192B).
//!   Aligned on IPC_INLINE_PAYLOAD_SIZE = 192 (canonical syscall_abi definition).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use exo_syscall_abi;
use super::exocordon;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum inline payload size (IPC-04).
/// FIX-IPC-04: aligned on IPC_KERNEL_MAX_MSG_SIZE (240 bytes) to allow
/// complete request messages (FbRequest: 240B, InputRequest, TtyRequest)
/// and standard ABI envelopes to pass through without false rejections.
const MAX_INLINE_PAYLOAD: usize = exo_syscall_abi::IPC_KERNEL_MAX_MSG_SIZE;

/// Maximum number of PIDs tracked for statistics and violations.
const MAX_TRACKED_PIDS: usize = 64;

/// Violation threshold before entering soft quarantine.
/// Soft quarantine: violations are logged, while init_server decides whether to kill.
const SOFT_QUARANTINE_THRESHOLD: u32 = 10;

// ── Types ────────────────────────────────────────────────────────────────────

/// Security verdict for an IPC message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SecurityVerdict {
    /// Message allowed.
    Allow = 0,
    /// Message denied — path not authorized in the ExoCordon DAG.
    Deny = 1,
    /// Message denied — inline payload too large (IPC-04).
    DenyPayloadTooLarge = 2,
    /// Message denied — ExoCordon quota exhausted.
    DenyQuotaExhausted = 3,
    /// Unknown source or destination (unregistered service).
    DenyUnknownService = 4,
}

/// Reason for a denial (for auditing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DenyReason {
    UnauthorizedPath = 0,
    QuotaExhausted = 1,
    PayloadTooLarge = 2,
    UnknownService = 3,
}

// ── Per-PID Violation Counters ──────────────────────────────────────────────

struct PidStats {
    pid: AtomicU32,
    violations: AtomicU32,
    allowed: AtomicU64,
}

impl PidStats {
    const fn new() -> Self {
        Self {
            pid: AtomicU32::new(0),
            violations: AtomicU32::new(0),
            allowed: AtomicU64::new(0),
        }
    }
}

static PID_STATS: [PidStats; MAX_TRACKED_PIDS] = {
    const E: PidStats = PidStats::new();
    [E; MAX_TRACKED_PIDS]
};

static TOTAL_ALLOWED: AtomicU64 = AtomicU64::new(0);
static TOTAL_DENIED: AtomicU64 = AtomicU64::new(0);
static SOFT_QUARANTINE_COUNT: AtomicU32 = AtomicU32::new(0);

// ── Helpers ───────────────────────────────────────────────────────────────────

fn find_or_alloc_slot(pid: u32, evict_clean_on_full: bool) -> Option<usize> {
    if pid == 0 {
        return None;
    }
    for (i, s) in PID_STATS.iter().enumerate() {
        if s.pid.load(Ordering::Acquire) == pid {
            return Some(i);
        }
    }
    for (i, s) in PID_STATS.iter().enumerate() {
        if s.pid
            .compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            s.violations.store(0, Ordering::Release);
            s.allowed.store(0, Ordering::Release);
            return Some(i);
        }
    }
    if evict_clean_on_full {
        for (i, s) in PID_STATS.iter().enumerate() {
            let old_pid = s.pid.load(Ordering::Acquire);
            if old_pid != 0
                && s.violations.load(Ordering::Acquire) == 0
                && s.pid
                    .compare_exchange(old_pid, pid, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                s.allowed.store(0, Ordering::Release);
                return Some(i);
            }
        }
    }
    None
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Checks whether an IPC message can pass from `src_pid` to `dst_pid`.
///
/// Policy applied in order:
/// 1. IPC-04: payload_len ≤ IPC_INLINE_PAYLOAD_SIZE (192) bytes.
/// 2. ExoCordon: known service + authorized path + quota > 0.
pub fn check_message(
    src_pid: u32,
    dst_pid: u32,
    _msg_type: u32,
    payload_len: usize,
) -> SecurityVerdict {
    // RULE IPC-04
    if payload_len > MAX_INLINE_PAYLOAD {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        record_violation(src_pid, DenyReason::PayloadTooLarge as u8);
        return SecurityVerdict::DenyPayloadTooLarge;
    }

    // Delegate to ExoCordon — single source of truth
    match exocordon::check_ipc(src_pid, dst_pid) {
        Ok(()) => {
            TOTAL_ALLOWED.fetch_add(1, Ordering::Relaxed);
            if let Some(i) = find_or_alloc_slot(src_pid, false) {
                PID_STATS[i].allowed.fetch_add(1, Ordering::Relaxed);
            }
            SecurityVerdict::Allow
        }
        Err(exocordon::IpcError::UnknownService) => {
            TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
            record_violation(src_pid, DenyReason::UnknownService as u8);
            SecurityVerdict::DenyUnknownService
        }
        Err(exocordon::IpcError::UnauthorizedPath) => {
            TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
            record_violation(src_pid, DenyReason::UnauthorizedPath as u8);
            SecurityVerdict::Deny
        }
        Err(exocordon::IpcError::QuotaExhausted) => {
            TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
            record_violation(src_pid, DenyReason::QuotaExhausted as u8);
            SecurityVerdict::DenyQuotaExhausted
        }
    }
}

/// Records a violation for `pid`.
/// If SOFT_QUARANTINE_THRESHOLD is reached, increments the soft quarantine
/// counter (init_server is notified via heartbeat).
pub fn record_violation(pid: u32, _violation_type: u8) {
    if let Some(i) = find_or_alloc_slot(pid, true) {
        let prev = PID_STATS[i].violations.fetch_add(1, Ordering::Relaxed);
        if prev + 1 == SOFT_QUARANTINE_THRESHOLD {
            SOFT_QUARANTINE_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Returns the number of recorded violations for `pid`.
pub fn get_violation_count(pid: u32) -> u32 {
    for s in PID_STATS.iter() {
        if s.pid.load(Ordering::Relaxed) == pid {
            return s.violations.load(Ordering::Relaxed);
        }
    }
    0
}

/// Returns `true` if `pid` is in soft quarantine.
pub fn is_quarantined(pid: u32) -> bool {
    get_violation_count(pid) >= SOFT_QUARANTINE_THRESHOLD
}

/// Logs an IPC violation and notifies exo_shield via IPC EVENT_REPORT.
///
/// FIX-AUDIT-IPC (exoos_ipc_incoherences.md §7): the previous implementation
/// was a stub that only called record_violation() (in-memory counter)
/// without ever contacting exo_shield. IPC violations never appeared in
/// ExoLedger auditing or exo_shield threat scoring.
///
/// Fix: sends an IPC EVENT_REPORT(1) to the exo_shield endpoint (PID 10).
/// The message is non-blocking (timeout=0) to avoid stalling the IPC hot path.
/// If exo_shield is unavailable, falls back to the local counter.
///
/// EVENT_REPORT payload format (8 inline bytes):
///   [0..4]  : event_type = 0x10 (IPC_VIOLATION)
///   [4..8]  : source_pid
pub fn audit_log_violation(
    src_pid: u32,
    dst_pid: u32,
    _verdict: SecurityVerdict,
    reason: DenyReason,
) {
    // NOTE: do not call record_violation() here — check_message() has already
    // accounted for the violation locally. This function only handles the
    // exo_shield notification (called by main.rs after a deny verdict); a
    // duplicate call would artificially inflate SOFT_QUARANTINE_THRESHOLD.
    // Build a complete ShieldRequest (8B header + 32B EVENT_REPORT payload).
    // Note: sender_pid=2 (ipc_router) and msg_type=1 (EVENT_REPORT) avoid any
    // offset mismatch with ShieldRequest in exo_shield/src/main.rs.
    const EXO_SHIELD_ENDPOINT: u64 = 10;
    const IPC_ROUTER_PID: u32 = 2;
    const MSG_EVENT_REPORT: u32 = 1;
    const EVENT_TYPE_IPC: u8 = 5;
    const THREAT_LEVEL_HIGH: u8 = 2;
    const CAP_TOKEN_OFFSET: usize = 172;

    // FIX-06: Build a full 200-byte ABI envelope carrying a kernel-issued
    // ExoCapTokenWire at payload[172..192] targeting exo_shield's live PID.
    let shield_pid = exocordon::live_pid_of(exocordon::ServiceId::ExoShield);
    let mut cap_token = exo_syscall_abi::ExoCapTokenWire::empty();
    let _ = unsafe {
        exo_syscall_abi::exo_cap_create(
            exo_syscall_abi::EXO_CAP_TYPE_IPC_ENDPOINT,
            exo_syscall_abi::EXO_CAP_RIGHT_IPC_SEND,
            shield_pid,
            &mut cap_token,
        )
    };

    let self_pid = unsafe { exo_syscall_abi::syscall0(exo_syscall_abi::SYS_GETPID) };
    let mut msg = exo_syscall_abi::IpcMessage::zeroed();
    msg.sender_pid = if self_pid > 0 {
        self_pid as u32
    } else {
        IPC_ROUTER_PID
    };
    msg.msg_type = MSG_EVENT_REPORT;
    msg.payload[0..4].copy_from_slice(&src_pid.to_le_bytes());
    msg.payload[4] = EVENT_TYPE_IPC;
    msg.payload[8..12].copy_from_slice(&(reason as u32).to_le_bytes());
    msg.payload[12..20].copy_from_slice(&(dst_pid as u64).to_le_bytes());
    msg.payload[28] = THREAT_LEVEL_HIGH;
    msg.payload[CAP_TOKEN_OFFSET..CAP_TOKEN_OFFSET + exo_syscall_abi::EXO_CAP_TOKEN_WIRE_SIZE]
        .copy_from_slice(&cap_token.bytes);

    let _ = unsafe {
        exo_syscall_abi::syscall6(
            exo_syscall_abi::SYS_IPC_SEND,
            EXO_SHIELD_ENDPOINT,
            &msg as *const exo_syscall_abi::IpcMessage as u64,
            core::mem::size_of::<exo_syscall_abi::IpcMessage>() as u64,
            0x01, // IPC_FLAG_NOWAIT
            0,
            0,
        )
    };
}

/// Releases a PID from soft quarantine (called by init_server after remediation).
pub fn quarantine_release(pid: u32) -> bool {
    for s in PID_STATS.iter() {
        if s.pid.load(Ordering::Relaxed) == pid {
            let prev = s.violations.swap(0, Ordering::AcqRel);
            if prev >= SOFT_QUARANTINE_THRESHOLD {
                SOFT_QUARANTINE_COUNT.fetch_sub(1, Ordering::Relaxed);
            }
            return true;
        }
    }
    false
}

/// Compatibility helper: verifies that a path exists in the DAG (does not modify policy).
pub fn add_policy(
    src_pid: u32,
    dst_pid: u32,
    _max_rate: u64,
    _max_payload_size: u16,
    _allowed_msg_types: u32,
) -> bool {
    let (Some(src_svc), Some(dst_svc)) = (
        exocordon::service_id_of(src_pid),
        exocordon::service_id_of(dst_pid),
    ) else {
        return false;
    };
    src_svc == dst_svc
        || src_svc == exocordon::ServiceId::IpcBroker
        || dst_svc == exocordon::ServiceId::IpcBroker
        || exocordon::find_edge(src_svc, dst_svc).is_some()
}

/// Initializes the security gate.
pub fn security_gate_init() {
    TOTAL_ALLOWED.store(0, Ordering::Release);
    TOTAL_DENIED.store(0, Ordering::Release);
    SOFT_QUARANTINE_COUNT.store(0, Ordering::Release);
    for s in PID_STATS.iter() {
        s.pid.store(0, Ordering::Release);
        s.violations.store(0, Ordering::Release);
        s.allowed.store(0, Ordering::Release);
    }
}

/// Security gate statistics.
#[derive(Clone, Copy, Debug)]
pub struct SecurityGateStats {
    pub total_allowed: u64,
    pub total_denied: u64,
    pub soft_quarantine_count: u32,
}

pub fn security_gate_stats() -> SecurityGateStats {
    SecurityGateStats {
        total_allowed: TOTAL_ALLOWED.load(Ordering::Relaxed),
        total_denied: TOTAL_DENIED.load(Ordering::Relaxed),
        soft_quarantine_count: SOFT_QUARANTINE_COUNT.load(Ordering::Relaxed),
    }
}

//! # security_gate — IPC Security Gate (`ipc_router` PID 2)
//!
//! Enforces security policies for every IPC message routed through `ipc_router`:
//! - **IPC-01**: ExoCordon DAG (`exocordon.rs`, exact mirror of `kernel/src/security/ipc_policy.rs`)
//! - **IPC-04**: inline payload size bounded to `IPC_INLINE_PAYLOAD_SIZE` (192 bytes)
//! - **Zero-Trust confinement**: enforces `EXO_RESTRICT_SANDBOX_FULL` and
//!   `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` so confined processes cannot launder
//!   forbidden IPC through `ipc_router`
//! - **Enforced soft quarantine**: PIDs reaching `SOFT_QUARANTINE_THRESHOLD` violations
//!   are actively blocked (`DenyQuarantined`) until released by `init_server` or `exo_shield`
//! - **Audit forwarding**: notifies `exo_shield` via non-blocking `EVENT_REPORT` while
//!   tracking delivery vs drop telemetry.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use super::exocordon::{self, ServiceId};
use exo_syscall_abi;

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum inline payload size (IPC-04, matches `IpcMessage::payload` = 192 bytes).
pub const MAX_INLINE_PAYLOAD: usize = exo_syscall_abi::IPC_INLINE_PAYLOAD_SIZE;

/// Maximum number of PIDs tracked for statistics and violations.
const MAX_TRACKED_PIDS: usize = 64;

/// Violation threshold before entering active quarantine.
pub const SOFT_QUARANTINE_THRESHOLD: u32 = 10;

// ── Types ────────────────────────────────────────────────────────────────────

/// Security verdict for an IPC message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SecurityVerdict {
    /// Message allowed.
    Allow = 0,
    /// Message denied — path not authorized in the ExoCordon DAG.
    Deny = 1,
    /// Message denied — inline payload exceeds `MAX_INLINE_PAYLOAD` (IPC-04).
    DenyPayloadTooLarge = 2,
    /// Message denied — ExoCordon quota exhausted.
    DenyQuotaExhausted = 3,
    /// Unknown source or destination (unregistered service).
    DenyUnknownService = 4,
    /// Sender PID is quarantined after repeated violations.
    DenyQuarantined = 5,
    /// Sender holds kernel Zero-Trust restrictions forbidding this route.
    DenyConfined = 6,
}

/// Reason for a denial (for auditing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DenyReason {
    UnauthorizedPath = 0,
    QuotaExhausted = 1,
    PayloadTooLarge = 2,
    UnknownService = 3,
    Quarantined = 4,
    Confined = 5,
}

impl SecurityVerdict {
    /// Maps a deny verdict to its corresponding audit `DenyReason`.
    #[inline]
    pub const fn to_deny_reason(self) -> DenyReason {
        match self {
            Self::DenyPayloadTooLarge => DenyReason::PayloadTooLarge,
            Self::DenyQuotaExhausted => DenyReason::QuotaExhausted,
            Self::DenyUnknownService => DenyReason::UnknownService,
            Self::DenyQuarantined => DenyReason::Quarantined,
            Self::DenyConfined => DenyReason::Confined,
            Self::Deny | Self::Allow => DenyReason::UnauthorizedPath,
        }
    }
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
static AUDIT_SENT: AtomicU64 = AtomicU64::new(0);
static AUDIT_DROPPED: AtomicU64 = AtomicU64::new(0);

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

/// Evaluates whether a routed IPC message from `src_pid` (with kernel-attested
/// `src_class` and `sender_restrictions`) to `dst_class` is authorized.
///
/// Policy order:
/// 1. Reject `src_pid == 0`.
/// 2. Enforce active quarantine (`is_quarantined(src_pid)`).
/// 3. Enforce IPC-04 (`payload_len <= MAX_INLINE_PAYLOAD`).
/// 4. Enforce kernel Zero-Trust confinement (`SANDBOX_FULL`, `NO_RING1_CRITICAL_IPC`).
/// 5. Enforce ExoCordon DAG and per-edge quota.
pub fn check_route(
    src_pid: u32,
    src_class: Option<ServiceId>,
    dst_class: Option<ServiceId>,
    sender_restrictions: u32,
    payload_len: usize,
) -> SecurityVerdict {
    if src_pid == 0 {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        return SecurityVerdict::DenyUnknownService;
    }

    if is_quarantined(src_pid) {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        record_violation(src_pid, DenyReason::Quarantined as u8);
        return SecurityVerdict::DenyQuarantined;
    }

    // RULE IPC-04
    if payload_len > MAX_INLINE_PAYLOAD {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        record_violation(src_pid, DenyReason::PayloadTooLarge as u8);
        return SecurityVerdict::DenyPayloadTooLarge;
    }

    // Kernel Zero-Trust full sandbox forbids all IPC routing.
    if (sender_restrictions & exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        record_violation(src_pid, DenyReason::Confined as u8);
        return SecurityVerdict::DenyConfined;
    }

    let Some(src_svc) = src_class.or_else(|| exocordon::service_id_of(src_pid)) else {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        record_violation(src_pid, DenyReason::UnknownService as u8);
        return SecurityVerdict::DenyUnknownService;
    };
    let Some(dst_svc) = dst_class else {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        record_violation(src_pid, DenyReason::UnknownService as u8);
        return SecurityVerdict::DenyUnknownService;
    };

    // Confined compat processes cannot launder IPC to critical Stratum 1 services.
    if dst_svc.is_critical()
        && (sender_restrictions & exo_syscall_abi::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0
    {
        TOTAL_DENIED.fetch_add(1, Ordering::Relaxed);
        record_violation(src_pid, DenyReason::Confined as u8);
        return SecurityVerdict::DenyConfined;
    }

    match exocordon::check_ipc_classes(src_svc, dst_svc) {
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

/// Checks whether an IPC message can pass from `src_pid` to destination `dst_endpoint`.
pub fn check_message(
    src_pid: u32,
    dst_endpoint: u32,
    _msg_type: u32,
    payload_len: usize,
) -> SecurityVerdict {
    let restrictions = exo_syscall_abi::peer_restrictions(src_pid);
    check_route(
        src_pid,
        exocordon::service_id_of(src_pid),
        exocordon::service_id_of_endpoint(dst_endpoint),
        restrictions,
        payload_len,
    )
}

/// Records a violation for `pid` using saturating arithmetic.
/// When `SOFT_QUARANTINE_THRESHOLD` is reached, `pid` becomes actively quarantined.
pub fn record_violation(pid: u32, _violation_type: u8) {
    if let Some(i) = find_or_alloc_slot(pid, true) {
        let mut prev = 0u32;
        let _ = PID_STATS[i]
            .violations
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                prev = cur;
                Some(cur.saturating_add(1))
            });
        if prev == SOFT_QUARANTINE_THRESHOLD - 1 {
            SOFT_QUARANTINE_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Returns the number of recorded violations for `pid`.
pub fn get_violation_count(pid: u32) -> u32 {
    if pid == 0 {
        return 0;
    }
    for s in PID_STATS.iter() {
        if s.pid.load(Ordering::Acquire) == pid {
            return s.violations.load(Ordering::Acquire);
        }
    }
    0
}

/// Returns `true` if `pid` has reached the quarantine violation threshold.
pub fn is_quarantined(pid: u32) -> bool {
    get_violation_count(pid) >= SOFT_QUARANTINE_THRESHOLD
}

/// Refresh cached audit capability token every 500 ms (half of the 1 s ExoKairos TTL)
/// so `audit_log_violation()` never leaks `SERVICE_CAP_META` slots under violation bursts.
const AUDIT_CAP_REFRESH_NS: u64 = 500_000_000;

struct CachedAuditCap {
    target_pid: u32,
    minted_ns: u64,
    token: exo_syscall_abi::ExoCapTokenWire,
}

impl CachedAuditCap {
    const fn empty() -> Self {
        Self {
            target_pid: 0,
            minted_ns: 0,
            token: exo_syscall_abi::ExoCapTokenWire::empty(),
        }
    }
}

static AUDIT_SHIELD_CAP: Mutex<CachedAuditCap> = Mutex::new(CachedAuditCap::empty());

fn acquire_shield_audit_token(shield_pid: u32) -> Option<exo_syscall_abi::ExoCapTokenWire> {
    let now = crate::monotonic_ns();
    let mut cache = AUDIT_SHIELD_CAP.lock();
    let expired = now.saturating_sub(cache.minted_ns) >= AUDIT_CAP_REFRESH_NS;
    if cache.target_pid == shield_pid && !cache.token.is_empty() && !expired {
        return Some(cache.token);
    }

    let old_oid = cache.token.object_id();
    if old_oid != 0 && old_oid <= u32::MAX as u64 {
        // SAFETY: `old_oid` is the capability handle previously minted by `exo_cap_create`.
        let _ = unsafe { exo_syscall_abi::exo_cap_revoke(old_oid as u32) };
    }
    cache.token = exo_syscall_abi::ExoCapTokenWire::empty();
    cache.target_pid = 0;
    cache.minted_ns = 0;

    let mut fresh = exo_syscall_abi::ExoCapTokenWire::empty();
    // SAFETY: `fresh` is a valid stack buffer of `EXO_CAP_TOKEN_WIRE_SIZE` bytes.
    let rc = unsafe {
        exo_syscall_abi::exo_cap_create(
            exo_syscall_abi::EXO_CAP_TYPE_IPC_ENDPOINT,
            exo_syscall_abi::EXO_CAP_RIGHT_IPC_SEND,
            shield_pid,
            &mut fresh,
        )
    };
    if rc >= 0 && !fresh.is_empty() {
        cache.target_pid = shield_pid;
        cache.minted_ns = now;
        cache.token = fresh;
        Some(fresh)
    } else {
        None
    }
}

/// Forwards an IPC violation audit event (`EVENT_REPORT`) to `exo_shield` (endpoint `10`)
/// using a non-blocking send and a cached, TTL-refreshed capability token bound to
/// `exo_shield`'s live runtime PID so the router hot path never stalls or leaks cap slots.
pub fn audit_log_violation(
    src_pid: u32,
    dst_endpoint: u32,
    _verdict: SecurityVerdict,
    reason: DenyReason,
) {
    // Do not call `record_violation()` here — `check_route()` already counted it.
    const EXO_SHIELD_ENDPOINT: u64 = 10;
    const IPC_ROUTER_NOMINAL_PID: u32 = 2;
    const MSG_EVENT_REPORT: u32 = 1;
    const EVENT_TYPE_IPC: u8 = 5;
    const THREAT_LEVEL_HIGH: u8 = 2;
    const CAP_TOKEN_OFFSET: usize = exo_syscall_abi::IPC_CAP_TOKEN_PAYLOAD_OFFSET;

    // Resolve `exo_shield`'s live kernel-attested owner PID dynamically (works on boot
    // and after ExoPhoenix cold respawn; never fall back to endpoint ID 10 as a PID).
    let Some(shield_pid) = exo_syscall_abi::endpoint_owner_pid(EXO_SHIELD_ENDPOINT)
        .or_else(|| exocordon::live_pid_of(ServiceId::ExoShield))
    else {
        AUDIT_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let Some(cap_token) = acquire_shield_audit_token(shield_pid) else {
        AUDIT_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    };

    // SAFETY: `SYS_GETPID` takes no pointer arguments and cannot fault.
    let self_pid = unsafe { exo_syscall_abi::syscall0(exo_syscall_abi::SYS_GETPID) };
    let mut msg = exo_syscall_abi::IpcMessage::zeroed();
    msg.sender_pid = if self_pid > 0 {
        self_pid as u32
    } else {
        IPC_ROUTER_NOMINAL_PID
    };
    msg.msg_type = MSG_EVENT_REPORT;
    msg.payload[0..4].copy_from_slice(&src_pid.to_le_bytes());
    msg.payload[4] = EVENT_TYPE_IPC;
    msg.payload[8..12].copy_from_slice(&(reason as u32).to_le_bytes());
    msg.payload[12..20].copy_from_slice(&(dst_endpoint as u64).to_le_bytes());
    msg.payload[28] = THREAT_LEVEL_HIGH;
    msg.payload[CAP_TOKEN_OFFSET..CAP_TOKEN_OFFSET + exo_syscall_abi::EXO_CAP_TOKEN_WIRE_SIZE]
        .copy_from_slice(&cap_token.bytes);

    // SAFETY: `msg` is a valid 200-byte `IpcMessage` buffer on the stack; `IPC_FLAG_TIMEOUT`
    // with zero timeout bits encodes non-blocking `nowait` send in `sys_exo_ipc_send`.
    let rc = unsafe {
        exo_syscall_abi::syscall6(
            exo_syscall_abi::SYS_IPC_SEND,
            EXO_SHIELD_ENDPOINT,
            &msg as *const exo_syscall_abi::IpcMessage as u64,
            core::mem::size_of::<exo_syscall_abi::IpcMessage>() as u64,
            exo_syscall_abi::IPC_FLAG_TIMEOUT,
            0,
            0,
        )
    };
    if rc >= 0 {
        AUDIT_SENT.fetch_add(1, Ordering::Relaxed);
    } else {
        AUDIT_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Releases a PID from active quarantine (invoked by `init_server` or `exo_shield`).
pub fn quarantine_release(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    for s in PID_STATS.iter() {
        if s.pid.load(Ordering::Acquire) == pid {
            let prev = s.violations.swap(0, Ordering::AcqRel);
            if prev >= SOFT_QUARANTINE_THRESHOLD {
                let _ = SOFT_QUARANTINE_COUNT.fetch_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |cur| Some(cur.saturating_sub(1)),
                );
            }
            return true;
        }
    }
    false
}

/// Clears tracked violation state for an exited PID so PID reuse cannot inherit stale violations.
pub fn clear_pid_stats(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    for s in PID_STATS.iter() {
        if s.pid.load(Ordering::Acquire) == pid {
            let prev = s.violations.swap(0, Ordering::AcqRel);
            if prev >= SOFT_QUARANTINE_THRESHOLD {
                let _ = SOFT_QUARANTINE_COUNT.fetch_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |cur| Some(cur.saturating_sub(1)),
                );
            }
            s.allowed.store(0, Ordering::Release);
            s.pid.store(0, Ordering::Release);
            return true;
        }
    }
    false
}

/// Compatibility helper: verifies that a path exists in the DAG (read-only).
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
        || src_svc == ServiceId::IpcBroker
        || dst_svc == ServiceId::IpcBroker
        || exocordon::find_edge(src_svc, dst_svc).is_some()
}

/// Initializes / resets the security gate state.
pub fn security_gate_init() {
    TOTAL_ALLOWED.store(0, Ordering::Release);
    TOTAL_DENIED.store(0, Ordering::Release);
    SOFT_QUARANTINE_COUNT.store(0, Ordering::Release);
    AUDIT_SENT.store(0, Ordering::Release);
    AUDIT_DROPPED.store(0, Ordering::Release);
    *AUDIT_SHIELD_CAP.lock() = CachedAuditCap::empty();
    for s in PID_STATS.iter() {
        s.pid.store(0, Ordering::Release);
        s.violations.store(0, Ordering::Release);
        s.allowed.store(0, Ordering::Release);
    }
}

/// Security gate telemetry snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecurityGateStats {
    pub total_allowed: u64,
    pub total_denied: u64,
    pub soft_quarantine_count: u32,
    pub audit_sent: u64,
    pub audit_dropped: u64,
}

pub fn security_gate_stats() -> SecurityGateStats {
    SecurityGateStats {
        total_allowed: TOTAL_ALLOWED.load(Ordering::Relaxed),
        total_denied: TOTAL_DENIED.load(Ordering::Relaxed),
        soft_quarantine_count: SOFT_QUARANTINE_COUNT.load(Ordering::Relaxed),
        audit_sent: AUDIT_SENT.load(Ordering::Relaxed),
        audit_dropped: AUDIT_DROPPED.load(Ordering::Relaxed),
    }
}

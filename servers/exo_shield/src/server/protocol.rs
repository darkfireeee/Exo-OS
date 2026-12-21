use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use exo_shield::{engine, ipc_gate};
use exo_syscall_abi as syscall;

// ── Message Types ───────────────────────────────────────────────────────────

pub const SCAN_REQUEST: u32 = 0;
pub const EVENT_REPORT: u32 = 1;
pub const QUARANTINE_CMD: u32 = 2;
pub const THREAT_QUERY: u32 = 3;
pub const POLICY_UPDATE: u32 = 4;
pub const HEARTBEAT: u32 = 5;
pub const PMC_ANOMALY_REPORT: u32 = 6;
pub const AUDIT_QUERY: u32 = 7;

// ── Reply Status Codes ──────────────────────────────────────────────────────

pub const SHIELD_OK: u32 = 0;
pub const SHIELD_ERR_ARGS: u32 = 1;
pub const SHIELD_ERR_BUSY: u32 = 2;
pub const SHIELD_ERR_NOT_FOUND: u32 = 3;
pub const SHIELD_ERR_DENIED: u32 = 4;
pub const SHIELD_ERR_CAP: u32 = 5;
pub const SHIELD_ERR_NOT_CONTAINED: u32 = 7;

const _: () = assert!(SHIELD_ERR_CAP == 5);

pub const POLICY_SIGNATURE_PATTERN_OFFSET: usize = 8;
pub const POLICY_SIGNATURE_PATTERN_LEN_OFFSET: usize =
    POLICY_SIGNATURE_PATTERN_OFFSET + engine::SIGNATURE_PATTERN_SIZE;
pub const POLICY_SIGNATURE_NAME_LEN_OFFSET: usize = POLICY_SIGNATURE_PATTERN_LEN_OFFSET + 1;
pub const POLICY_SIGNATURE_NAME_OFFSET: usize = POLICY_SIGNATURE_NAME_LEN_OFFSET + 1;
const _: () = assert!(
    POLICY_SIGNATURE_NAME_OFFSET + engine::MAX_SIG_NAME <= syscall::IPC_INLINE_PAYLOAD_SIZE,
    "POLICY_UPDATE signature payload must fit in one IPC envelope"
);

// ── IPC Message Structures ──────────────────────────────────────────────────

/// Incoming IPC request (200 bytes).
///
/// When `ipc_gate` classifies a request as privileged, `payload[172..192]`
/// carries an `ExoCapTokenWire` targeting the live exo_shield service PID.
#[repr(C)]
pub struct ShieldRequest {
    pub sender_pid: u32,
    pub msg_type: u32,
    pub payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
}

const _: () = assert!(core::mem::size_of::<ShieldRequest>() == syscall::IPC_ENVELOPE_SIZE);
const _: () = assert!(core::mem::offset_of!(ShieldRequest, payload) == syscall::IPC_HEADER_SIZE);

/// Outgoing IPC reply (60 bytes: 4-byte status + 56-byte inline payload).
#[repr(C)]
pub struct ShieldReply {
    pub status: u32,
    pub data: [u8; 56],
}

const _: () = assert!(core::mem::size_of::<ShieldReply>() == 60);

impl ShieldReply {
    pub fn new(status: u32) -> Self {
        ShieldReply {
            status,
            data: [0u8; 56],
        }
    }
}

// ── IPC Constants ───────────────────────────────────────────────────────────

/// Bounded reply timeout (ms) so stalled clients cannot deadlock exo_shield.
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;
/// FIX-05: Monotonic upper bound between `drain_shield_feed()` / maintenance runs
/// (must be even because bit 0 of flags encodes `IPC_FLAG_TIMEOUT`).
pub const MAINTENANCE_INTERVAL_MS: u64 = 200;
pub const IPC_FLAG_TIMEOUT: u64 = syscall::IPC_FLAG_TIMEOUT;
pub const ETIMEDOUT: i64 = syscall::ETIMEDOUT;
pub const EXO_SHIELD_ENDPOINT: u64 = 10;
// FIX-SHIELD-PID (exoos_ipc_incoherences.md §3): exo_shield's IPC policy identity
// is 10 (= EXO_SHIELD_ENDPOINT). The old value 12 collided with
// TTY_SERVER_ENDPOINT and, after the policy.rs fix, caused all requests
// to fall through to the default Deny (no rule for dst=12).
// Imported from ipc_gate::policy to prevent any divergence.
pub const EXO_SHIELD_POLICY_ID: u32 = ipc_gate::policy::EXO_SHIELD_PID;
const _: () = assert!(EXO_SHIELD_POLICY_ID as u64 == EXO_SHIELD_ENDPOINT);
const _: () = assert!(syscall::EXO_CAP_TOKEN_WIRE_SIZE == ipc_gate::EXO_SHIELD_CAP_TOKEN_LEN);

/// Actual runtime PID of exo_shield, read via SYS_GETPID at boot.
/// Required by exo_cap_check: the kernel requires caller_pid == target_pid, so the
/// target of the capability check must be our effective PID (not a conventional
/// static PID that could diverge from the actual spawn order).
pub static RUNTIME_PID: AtomicU32 = AtomicU32::new(0);

#[inline]
pub fn runtime_pid() -> u32 {
    RUNTIME_PID.load(Ordering::Relaxed)
}

// ── Global Statistics ───────────────────────────────────────────────────────

pub static REQUESTS_TOTAL: AtomicU64 = AtomicU64::new(0);
pub static REQUESTS_OK: AtomicU64 = AtomicU64::new(0);
pub static REQUESTS_ERR: AtomicU64 = AtomicU64::new(0);
pub static IPC_RECV_TIMEOUTS: AtomicU32 = AtomicU32::new(0);
pub static PERIODIC_SCAN_TICKS: AtomicU64 = AtomicU64::new(0);
pub static MAINTENANCE_TICKS: AtomicU64 = AtomicU64::new(0);
pub static CONTAINMENT_KILLS: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

/// FIX-05: Monotonic millisecond clock used to schedule non-starvable maintenance.
pub fn monotonic_ms() -> u64 {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid stack-allocated `#[repr(C)]` `Timespec` writable by the kernel.
    let rc = unsafe {
        syscall::syscall2(
            syscall::SYS_CLOCK_GETTIME,
            1, // CLOCK_MONOTONIC
            &mut ts as *mut Timespec as u64,
        )
    };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000)
            .saturating_add((ts.tv_nsec as u64) / 1_000_000)
    } else {
        read_tsc() / 2_000_000
    }
}

// ── Global Tick Counter ─────────────────────────────────────────────────────

pub static GLOBAL_TICK: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn boot_log(bytes: &[u8]) {
    syscall::boot_log(bytes);
}

pub fn current_tick() -> u64 {
    GLOBAL_TICK.load(Ordering::Relaxed)
}

pub fn advance_tick() {
    GLOBAL_TICK.fetch_add(1, Ordering::Relaxed);
}

#[inline(always)]
pub fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is a read-only unprivileged x86_64 instruction with no memory side effects.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

// ── Payload Parsing Helpers ─────────────────────────────────────────────────

pub fn read_u32_le(payload: &[u8], offset: usize) -> u32 {
    if offset + 4 > payload.len() {
        return 0;
    }
    u32::from_le_bytes([
        payload[offset],
        payload[offset + 1],
        payload[offset + 2],
        payload[offset + 3],
    ])
}

pub fn read_u64_le(payload: &[u8], offset: usize) -> u64 {
    if offset + 8 > payload.len() {
        return 0;
    }
    u64::from_le_bytes([
        payload[offset],
        payload[offset + 1],
        payload[offset + 2],
        payload[offset + 3],
        payload[offset + 4],
        payload[offset + 5],
        payload[offset + 6],
        payload[offset + 7],
    ])
}


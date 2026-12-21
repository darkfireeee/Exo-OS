#![no_std]

pub mod exocordon;
pub mod load_balancer;
pub mod registry;
pub mod router;
pub mod security_gate;

// ── Wire Protocol Opcodes ────────────────────────────────────────────────────

/// Register a service endpoint (kernel-attested against `SYS_IPC_LOOKUP` + `peer_service_class`).
pub const IPC_MSG_REGISTER: u32 = 0;
/// Route an authenticated message through `security_gate`, `router`, and `load_balancer`.
pub const IPC_MSG_ROUTE: u32 = 1;
/// Service heartbeat and liveness probe (replies with 4-byte router PID).
pub const IPC_MSG_HEARTBEAT: u32 = 2;
/// Lookup a service endpoint by name (enforces kernel confinement flags).
pub const IPC_MSG_LOOKUP: u32 = 3;
/// Unregister a service PID (allowed for `init_server`, `exo_shield`, or self).
pub const IPC_MSG_UNREGISTER: u32 = 4;
/// Query live router & security gate telemetry (`RouterStatsWire`).
pub const IPC_MSG_STATS: u32 = 5;
/// Release a PID from `security_gate` soft quarantine (`init_server` or `exo_shield` only).
pub const IPC_MSG_QUARANTINE_RELEASE: u32 = 6;

/// Wire reply structure returned by `IPC_MSG_STATS` (80 bytes, fits inline payload).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouterStatsWire {
    pub total_allowed: u64,
    pub total_denied: u64,
    pub audit_sent: u64,
    pub audit_dropped: u64,
    pub total_routed: u64,
    pub total_dropped: u64,
    pub total_bytes: u64,
    pub soft_quarantine_count: u32,
    pub registered_services: u32,
    pub active_routes: u32,
    pub dead_routes: u32,
    pub ipc_recv_timeouts: u32,
    pub _reserved: u32,
}

const _: () = assert!(
    core::mem::size_of::<RouterStatsWire>() == 80,
    "RouterStatsWire layout must remain 80 bytes"
);
const _: () = assert!(
    core::mem::size_of::<RouterStatsWire>() <= exo_syscall_abi::IPC_INLINE_PAYLOAD_SIZE,
    "RouterStatsWire must fit inside IPC_INLINE_PAYLOAD_SIZE"
);

/// Monotonic nanosecond clock shared by `exocordon`, `router`, and `load_balancer`.
///
/// Uses `SYS_CLOCK_GETTIME(CLOCK_MONOTONIC)` on bare-metal Exo-OS instead of
/// assuming a fixed 3 GHz TSC frequency (which breaks under QEMU TCG and across
/// heterogeneous CPUs). On host unit tests, falls back to a monotonic atomic
/// counter (callers can also invoke the explicit `_at(now_ns)` functions).
pub fn monotonic_ns() -> u64 {
    #[cfg(target_os = "none")]
    {
        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }
        const CLOCK_MONOTONIC: u64 = 1;
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid stack-allocated `Timespec` writable by the kernel.
        let rc = unsafe {
            exo_syscall_abi::syscall2(
                exo_syscall_abi::SYS_CLOCK_GETTIME,
                CLOCK_MONOTONIC,
                &mut ts as *mut Timespec as u64,
            )
        };
        if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64);
        }
        0
    }
    #[cfg(not(target_os = "none"))]
    {
        use core::sync::atomic::{AtomicU64, Ordering};
        static HOST_CLOCK_NS: AtomicU64 = AtomicU64::new(1_000_000_000);
        HOST_CLOCK_NS.fetch_add(1_000, Ordering::Relaxed)
    }
}

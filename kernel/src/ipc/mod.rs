// ipc/mod.rs — Messages between the servers of the system, and the kernel's calls to them.
//
//   core/     — types and constants
//   endpoint/ — names of the endpoints
//   channel/  — the mailboxes behind every message
//   rpc/      — a request and its answer
//   stats/    — the counters that `exo_perf_read` shows
//
// Memory that programs share is that of `memory/` (mmap, `exo_mem_share`).
//
// Lock order: IPC locks come after those of the memory, the scheduler and security.
//
// RULE IPC-ROOT-01: ipc_init() must be called BEFORE any IPC operation.
// RULE IPC-ROOT-02: no imports of fs/ or process/ modules from this module.

pub mod channel;
pub mod core;
pub mod endpoint;
pub mod rpc;
pub mod stats;

use exo_types::IpcEndpoint;

pub use core::types::{EndpointId, IpcError};
pub use stats::counters::{IpcStatsSnapshot, IPC_STATS};

/// Sends a bounded, non-blocking IRQ notification to a driver endpoint.
///
/// Canonical payload:
/// - byte 0   : IRQ number
/// - bytes 1..8: wave generation little-endian
pub fn send_irq_notification(
    endpoint: &IpcEndpoint,
    irq: u8,
    wave_gen: u64,
) -> Result<(), IpcError> {
    if endpoint.pid == 0 {
        return Err(IpcError::InvalidEndpoint);
    }
    let endpoint_id = EndpointId::new(endpoint.address()).ok_or(IpcError::NullEndpoint)?;

    let mut payload = [0u8; 9];
    payload[0] = irq;
    payload[1..].copy_from_slice(&wave_gen.to_le_bytes());

    channel::raw::try_send_raw_nowait(endpoint_id, &payload).map(|_| ())
}

// ---------------------------------------------------------------------------
// Global IPC initialization
// ---------------------------------------------------------------------------

/// Makes the registry of names ready. Called once at boot, before any IPC.
pub fn ipc_init() {
    // SAFETY: it only says that the static registry may be used.
    unsafe { endpoint::registry::init_endpoint_registry() };
}

/// Returns a snapshot of global IPC statistics.
pub fn ipc_stats_snapshot() -> IpcStatsSnapshot {
    IPC_STATS.snapshot()
}

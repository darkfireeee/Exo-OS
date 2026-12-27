//! ExoPhoenix handoff (Phase 3.6).
//!
//! Applied constraints:
//! - G4: IPI 0xF1 + soft revoke IOMMU launched within the same window.
//! - S-N1: hard revoke + IOTLB flush.
//! - S9: `SSR_HANDOFF_FLAG` in Release/Acquire.
//! - S10: SSR addressing via `apic_to_slot` (never `apic_id*64`).
//! - S1: no explicit spinlock in this module.
//! - G8: no SIPI re-issuance (handled solely in stage0).

mod devices;
mod flags;
mod freeze;
mod keys;
mod switch;
mod telemetry;
#[cfg(test)]
mod tests;

pub use freeze::{FREEZE_TIMEOUT_MS, count_acked_peer_cores};
pub(crate) use keys::{WakeError, find_crypto_server_runtime_pid, renew_keys};
pub use switch::{force_phoenix_switch_cycle, force_phoenix_switch_cycle_with_mode};

#[cfg(not(test))]
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};

#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;
use keys::PhoenixWakeRequest;

static IOMMU_DRAIN_CONFIRMED: AtomicBool = AtomicBool::new(false);
static FORGE_FAILURE_COUNT: AtomicU32 = AtomicU32::new(0);
static PHOENIX_CYCLE_COUNTER: AtomicU32 = AtomicU32::new(0);
static PHOENIX_FALLBACK_EPOCH: AtomicU64 = AtomicU64::new(0);

const _: () = assert!(
    core::mem::size_of::<PhoenixWakeRequest>() <= crate::ipc::core::constants::MAX_MSG_SIZE,
    "PhoenixWakeRequest exceeds MAX_MSG_SIZE"
);

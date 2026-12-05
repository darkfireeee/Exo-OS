//! `exo-phoenix-ssr` — Shared Status Region (SSR) for ExoPhoenix.
//!
//! The SSR is a 64 KiB physical region at address `0x0100_0000`,
//! shared between Kernel A and Kernel B for ExoPhoenix handoffs.
//!
//! **CORR-02**: `SSR_MAX_CORES_LAYOUT = 256` (not 64).
//!
//! # Simplified layout
//! ```text
//! [0x0000] Magic/version   u64
//! [0x0008] handoff_flag    u64     ← Kernel B → A
//! [0x0040] cmd_b2a         [u8;64] ← IPI ring B→A
//! [0x0080] freeze_ack[]    u32×256 ← per-core isolation ACK    (1 KiB)
//! [0x4000] pmc_snapshot[]  [u8;64]×256 ← PMC snapshots         (16 KiB)
//! [0x8000] log_audit       [u8;16384] ← audit log              (16 KiB)
//! [0xC000] metrics         [u8;16384] ← aggregated metrics     (16 KiB)
//! [0x10000] --- end SSR ---
//! ```

#![no_std]

pub mod metrics;

use core::sync::atomic::{AtomicU32, Ordering};

// ─── Safety contract for stateful libraries ──────────────────────────────────

/// Generic error returned when a library cannot prepare or restore its state
/// around an ExoPhoenix switch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhoenixError {
    Busy,
    Unsupported,
    CorruptState,
}

/// Recovery policy required for a stateful service or library (ExoPhoenix 3 Strata O(1)).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum PhoenixRecovery {
    /// Stratum 1 ONLY (closed list: 6 critical servers + fb_server).
    /// Blocks PrepareIsolation and RESTORE_SEQUENCE.
    CriticalSync = 1,
    /// Stratum 2 (MANDATORY DEFAULT for any new module).
    /// Transient state (CORR-54): excluded from PrepareIsolation, killed on freeze,
    /// and restarted in parallel by `init_server` after the 1 s SLA completes.
    TransientAsync = 2,
    Stateless = 3,
    Transactional = 4,
    RecreateAfterSwitch = 5,
    SerializeBeforeSwitch = 6,
    InvalidateBeforeSwitch = 7,
}

/// Mandatory contract for any library or service holding cross-IPC state.
pub trait PhoenixSafe {
    /// By default, any new component belongs to Stratum 2 (`TransientAsync`).
    const RECOVERY: PhoenixRecovery = PhoenixRecovery::TransientAsync;

    /// Called before the A/B switch.
    fn on_pre_switch(&self) -> Result<(), PhoenixError> {
        Ok(())
    }

    /// Called after the switch on the active kernel.
    fn on_post_switch(&self) -> Result<(), PhoenixError> {
        Ok(())
    }

    /// Indicates whether the library holds no state to restore.
    fn is_stateless(&self) -> bool {
        matches!(Self::RECOVERY, PhoenixRecovery::Stateless)
    }

    /// Indicates whether the component belongs to the closed Stratum 1 list.
    fn is_strate1_critical(&self) -> bool {
        matches!(Self::RECOVERY, PhoenixRecovery::CriticalSync)
    }
}

// ─── Address + size ───────────────────────────────────────────────────────────

/// SSR physical base address.
pub const SSR_BASE_PHYS: u64 = 0x0100_0000;

/// SSR size in bytes (64 KiB).
pub const SSR_SIZE: usize = 0x1_0000;

// ─── Magic / version v7 ─────────────────────────────────────────────────────

/// ExoPhoenix SSR magic (`EXPH` in ASCII).
pub const SSR_MAGIC: u32 = 0x4558_5048;

/// SSR layout major version. v7 is an incompatible change from v6.
pub const SSR_LAYOUT_MAJOR: u16 = 7;

/// SSR layout compatible minor version.
pub const SSR_LAYOUT_MINOR: u16 = 0;

/// Compatibility word stored at `SSR_MAGIC_OFFSET`.
pub const SSR_MAGIC_VERSION: u64 =
    compose_magic_version(SSR_MAGIC, SSR_LAYOUT_MAJOR, SSR_LAYOUT_MINOR);

#[inline(always)]
pub const fn compose_magic_version(magic: u32, major: u16, minor: u16) -> u64 {
    ((magic as u64) << 32) | ((major as u64) << 16) | minor as u64
}

#[inline(always)]
pub const fn magic_from_magic_version(value: u64) -> u32 {
    (value >> 32) as u32
}

#[inline(always)]
pub const fn major_from_magic_version(value: u64) -> u16 {
    ((value >> 16) & 0xFFFF) as u16
}

#[inline(always)]
pub const fn minor_from_magic_version(value: u64) -> u16 {
    (value & 0xFFFF) as u16
}

/// Verifies that the SSR word read at boot is compatible with the compiled library.
#[inline(always)]
pub const fn is_compatible_magic_version(value: u64) -> bool {
    magic_from_magic_version(value) == SSR_MAGIC
        && major_from_magic_version(value) == SSR_LAYOUT_MAJOR
        && minor_from_magic_version(value) <= SSR_LAYOUT_MINOR
}

// ─── Layout constants (CORR-02) ──────────────────────────────────────────────

/// Maximum number of cores supported in the SSR layout.
/// **CORR-02**: must be 256, not 64.
pub const SSR_MAX_CORES_LAYOUT: usize = 256;

/// APIC ID of the Kernel B control core (ExoPhoenix).
pub const KERNEL_B_APIC_ID: u32 = 0;

/// Size of a per-core PMC snapshot (bytes).
pub const SSR_PMC_SNAPSHOT_SIZE: usize = 64;
/// Size of the audit log region.
pub const SSR_LOG_AUDIT_SIZE: usize = 16 * 1024;
/// Size of the metrics region.
pub const SSR_METRICS_SIZE: usize = 16 * 1024;

/// Contractual physical offset in the Kernel A image for the liveness mirror.
///
/// Kernel A must write the nonce read from `SSR_LIVENESS_NONCE` to
/// `KERNEL_LOAD_PHYS_ADDR + A_LIVENESS_MIRROR_OFFSET`.
pub const A_LIVENESS_MIRROR_OFFSET: u64 = 0x0100;

// ─── Handoff states ──────────────────────────────────────────────────────────

pub const HANDOFF_NORMAL: u64 = 0;
pub const HANDOFF_FREEZE_REQ: u64 = 1;
pub const HANDOFF_FREEZE_ACK_ALL: u64 = 2;
pub const HANDOFF_B_ACTIVE: u64 = 3;
/// Non-cooperative emergency crash (panic!() / fatal Ring 0 exception / ExoNmi).
pub const HANDOFF_EMERGENCY_CRASH: u64 = 4;

/// CORR-33 marker for an uncooperative AP released after a 100 ms timeout.
pub const FREEZE_ACK_DEAD: u32 = 0xDEAD_0001;

// ─── SSR offsets ─────────────────────────────────────────────────────────────

/// `[0x0000]` SSR magic / version (u64).
pub const SSR_MAGIC_OFFSET: usize = 0x0000;
/// `[0x0008]` Kernel B → A handoff flag (atomic u64).
pub const SSR_HANDOFF_FLAG_OFFSET: usize = 0x0008;
/// `[0x0010]` Kernel B → A liveness nonce (atomic u64).
pub const SSR_LIVENESS_NONCE_OFFSET: usize = 0x0010;
/// `[0x0018]` Cross-kernel shared SSR seqlock (atomic u64).
pub const SSR_SEQLOCK_OFFSET: usize = 0x0018;
/// `[0x0020]` Kernel A monotonic heartbeat (atomic u64, incremented every 20 ms — P5.1).
pub const SSR_KERNEL_A_HEARTBEAT_OFFSET: usize = 0x0020;
/// `[0x0040]` B → A command ring (64 bytes).
pub const SSR_CMD_B2A_OFFSET: usize = 0x0040;
/// `[0x0080]` Per-core freeze ACK — u32 × 256 = 1 KiB.
pub const SSR_FREEZE_ACK_OFFSET: usize = 0x0080;
/// `[0x0480]` Ring 0 crash / panic code (atomic u64, no-alloc/no-lock — P5.2).
pub const SSR_CRASH_CODE_OFFSET: usize = 0x0480;
/// `[0x0488]` Ring 0 fault RIP (atomic u64 — P5.2).
pub const SSR_CRASH_RIP_OFFSET: usize = 0x0488;
/// `[0x0490]` Ring 0 fault CR2 (atomic u64 — P5.2).
pub const SSR_CRASH_CR2_OFFSET: usize = 0x0490;
/// `[0x0498]` Faulting Ring 0 CPU ID (atomic u64 — P5.2).
pub const SSR_CRASH_CPU_OFFSET: usize = 0x0498;
/// `[0x04A0]` Observed ExoNmi strike counter (atomic u64 — P5.1).
pub const SSR_NMI_STRIKES_OFFSET: usize = 0x04A0;
/// `[0x4000]` Per-core PMC snapshots — 64 B × 256 = 16 KiB.
pub const SSR_PMC_OFFSET: usize = 0x4000;
/// `[0x8000]` Audit log (16 KiB).
pub const SSR_LOG_AUDIT_OFFSET: usize = 0x8000;
/// `[0xC000]` Aggregated metrics (16 KiB).
pub const SSR_METRICS_OFFSET: usize = 0xC000;

// ─── Static assertions (checked at compile time) ──────────────────────────────

const _: () = assert!(
    SSR_SIZE == 0x1_0000,
    "SSR: taille doit être 64 KiO (0x10000)"
);

const _: () = assert!(
    SSR_KERNEL_A_HEARTBEAT_OFFSET + 8 <= SSR_CMD_B2A_OFFSET,
    "SSR: heartbeat dépasse cmd_b2a"
);

const _: () = assert!(
    SSR_FREEZE_ACK_OFFSET + SSR_MAX_CORES_LAYOUT * 4 <= SSR_CRASH_CODE_OFFSET,
    "SSR: zone freeze_ack dépasse la zone crash"
);

const _: () = assert!(
    SSR_NMI_STRIKES_OFFSET + 8 <= SSR_PMC_OFFSET,
    "SSR: zone crash/nmi dépasse la zone PMC"
);

const _: () = assert!(
    SSR_PMC_OFFSET + SSR_MAX_CORES_LAYOUT * SSR_PMC_SNAPSHOT_SIZE <= SSR_LOG_AUDIT_OFFSET,
    "SSR: zone PMC dépasse la zone log_audit"
);

const _: () = assert!(
    SSR_LOG_AUDIT_OFFSET + SSR_LOG_AUDIT_SIZE <= SSR_METRICS_OFFSET,
    "SSR: zone log_audit dépasse la zone métriques"
);

const _: () = assert!(
    SSR_METRICS_OFFSET + SSR_METRICS_SIZE <= SSR_SIZE,
    "SSR: zone métriques doit être dans la SSR"
);

// ─── Active core count at runtime ────────────────────────────────────────────

/// Number of active logical cores at runtime (initialized by stage0).
/// Must always be `≤ SSR_MAX_CORES_LAYOUT`.
pub static MAX_CORES_RUNTIME: AtomicU32 = AtomicU32::new(1);

/// Reads the active core count (Relaxed — stable after init).
#[inline(always)]
pub fn active_cores() -> u32 {
    MAX_CORES_RUNTIME.load(Ordering::Relaxed)
}

/// Initializes the core count (called ONCE by stage0).
#[inline(always)]
pub fn init_core_count(n: u32) {
    debug_assert!(
        n as usize <= SSR_MAX_CORES_LAYOUT,
        "nombre de cœurs dépasse SSR_MAX_CORES_LAYOUT"
    );
    MAX_CORES_RUNTIME.store(n, Ordering::Release);
}

// ─── Per-core offset calculation ─────────────────────────────────────────────

/// Computes the SSR offset of the freeze ACK for core `apic_id`.
///
/// `freeze_ack[apic_id]` is a `u32` at address
/// `SSR_BASE_PHYS + freeze_ack_offset(apic_id)`.
#[inline(always)]
pub const fn freeze_ack_offset(apic_id: u32) -> usize {
    SSR_FREEZE_ACK_OFFSET + apic_id as usize * 4
}

/// Computes the SSR offset of the PMC snapshot for core `apic_id`.
///
/// Each snapshot is `SSR_PMC_SNAPSHOT_SIZE` = 64 bytes.
#[inline(always)]
pub const fn pmc_snapshot_offset(apic_id: u32) -> usize {
    SSR_PMC_OFFSET + apic_id as usize * SSR_PMC_SNAPSHOT_SIZE
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freeze_ack_bounds() {
        assert_eq!(freeze_ack_offset(0), SSR_FREEZE_ACK_OFFSET);
        let last = freeze_ack_offset(SSR_MAX_CORES_LAYOUT as u32 - 1);
        assert!(
            last + 4 <= SSR_PMC_OFFSET,
            "dernier freeze_ack dépasse la zone PMC"
        );
    }

    #[test]
    fn pmc_snapshot_bounds() {
        assert_eq!(pmc_snapshot_offset(0), SSR_PMC_OFFSET);
        let last = pmc_snapshot_offset(SSR_MAX_CORES_LAYOUT as u32 - 1);
        assert!(
            last + SSR_PMC_SNAPSHOT_SIZE <= SSR_LOG_AUDIT_OFFSET,
            "dernier snapshot PMC dépasse la zone log_audit"
        );
    }

    #[test]
    fn layout_fits_in_ssr() {
        assert!(
            SSR_METRICS_OFFSET + SSR_METRICS_SIZE <= SSR_SIZE,
            "zone métriques + fin dépasse SSR_SIZE"
        );
    }

    #[test]
    fn magic_version_roundtrip() {
        assert_eq!(magic_from_magic_version(SSR_MAGIC_VERSION), SSR_MAGIC);
        assert_eq!(
            major_from_magic_version(SSR_MAGIC_VERSION),
            SSR_LAYOUT_MAJOR
        );
        assert_eq!(
            minor_from_magic_version(SSR_MAGIC_VERSION),
            SSR_LAYOUT_MINOR
        );
        assert!(is_compatible_magic_version(SSR_MAGIC_VERSION));
        assert!(!is_compatible_magic_version(compose_magic_version(
            SSR_MAGIC, 6, 0
        )));
    }
}

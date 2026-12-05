//! ssr_layout.rs — Shared Status Region (SSR) Layout for ExoPhoenix (#![no_std])
//!
//! Specification: docs/Vision v0.2.0/SPEC-EXOPHOENIX-STRATA.md
//!
//! The SSR is a 64 KiB physical region at address `0x0100_0000`,
//! shared between Kernel A and Kernel B for ExoPhoenix handoffs.
//!
//! **CORR-02**: `SSR_MAX_CORES_LAYOUT = 256` (supports up to 256 cores).

/// Base physical address of the SSR (0x0100_0000)
pub const SSR_BASE_PHYS: u64 = 0x0100_0000;

/// Size of the SSR in bytes (64 KiB)
pub const SSR_SIZE: usize = 0x1_0000;

/// ExoPhoenix SSR magic (`EXPH` in ASCII)
pub const SSR_MAGIC: u32 = 0x4558_5048;

/// SSR layout major version (v7)
pub const SSR_LAYOUT_MAJOR: u16 = 7;

/// Compatible SSR layout minor version
pub const SSR_LAYOUT_MINOR: u16 = 0;

/// Maximum number of cores supported in the SSR layout (CORR-02)
pub const SSR_MAX_CORES_LAYOUT: usize = 256;

/// APIC ID of the Kernel B control core (ExoPhoenix)
pub const KERNEL_B_APIC_ID: u32 = 0;

/// Size of a per-core PMC snapshot (bytes)
pub const SSR_PMC_SNAPSHOT_SIZE: usize = 64;
/// Size of the audit log region (16 KiB)
pub const SSR_LOG_AUDIT_SIZE: usize = 16 * 1024;
/// Size of the metrics region (16 KiB)
pub const SSR_METRICS_SIZE: usize = 16 * 1024;

/// Normal kernel execution state
pub const HANDOFF_NORMAL: u64 = 0;
/// Freeze request issued by Kernel B
pub const HANDOFF_FREEZE_REQ: u64 = 1;
/// Full freeze acknowledgment by all cores
pub const HANDOFF_FREEZE_ACK_ALL: u64 = 2;
/// Kernel B active and in control
pub const HANDOFF_B_ACTIVE: u64 = 3;

/// Combined compatibility word (magic 32b, major 16b, minor 16b)
#[inline(always)]
pub const fn compose_magic_version(magic: u32, major: u16, minor: u16) -> u64 {
    ((magic as u64) << 32) | ((major as u64) << 16) | (minor as u64)
}

/// SSR handoff control header
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsrHeader {
    /// Combined magic and versions word
    pub magic_version: u64,
    /// Handoff state flag
    pub handoff_flag: u64,
    /// Switchover epoch generation number
    pub epoch_generation: u64,
    /// Liveness nonce
    pub liveness_nonce: u64,
    /// Active kernel identifier (0 = A, 1 = B)
    pub active_kernel: u32,
    /// Reserved for alignment
    pub reserved: u32,
    /// Inter-kernel IPI command ring from B to A
    pub cmd_ring_b2a: [u8; 64],
}

impl SsrHeader {
    /// Initializes an SSR header with default values
    pub const fn empty() -> Self {
        Self {
            magic_version: compose_magic_version(SSR_MAGIC, SSR_LAYOUT_MAJOR, SSR_LAYOUT_MINOR),
            handoff_flag: HANDOFF_NORMAL,
            epoch_generation: 0,
            liveness_nonce: 0,
            active_kernel: 0,
            reserved: 0,
            cmd_ring_b2a: [0u8; 64],
        }
    }
}

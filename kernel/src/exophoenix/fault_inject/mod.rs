//! # `kernel/src/exophoenix/fault_inject` — Destructive Fault Injection & Qualification Hooks (P5.0–P8)
//!
//! **ABSOLUTE CONFINEMENT (`P5.0` / `F0`)**:
//! This entire module is compiled **ONLY** when `--features phoenix-fault-injection` is enabled.
//! It is NEVER included in `default`, `make release`, or `EXO_PROFILE=pure` binaries, and
//! every destructive subcommand (`10..=18`) additionally requires a valid `CAP_PHOENIX_FAULT_INJECT`
//! `CapToken` bound to the calling privileged qualification runner.

mod dispatch;
mod dma;
mod kernel;
mod nic;
mod nic_queues;
mod stall;
mod stress;

pub use dispatch::{
    FAULT_AP_STALL_FREEZE, FAULT_CRYPTO_AEAD_NONCE_VERIFY, FAULT_DMA_IOMMU_STRESS,
    FAULT_EXOFS_CRASH_MID_EPOCH, FAULT_EXOVEIL_AND_P0_STRESS, FAULT_IRQ_STORM_AND_MASKED_SINCE,
    FAULT_KERNEL_A_DEADLOCK, FAULT_KERNEL_A_PANIC, FAULT_KERNEL_A_TEXT_CORRUPT,
    FAULT_STRATE1_COLD_KILL, PhoenixLeakSnapshot, SUBCMD_MINT_FAULT_CAP, dispatch_fault_injection,
};
pub use dma::phoenix_inject_dma_iommu_stress;
pub use kernel::{
    phoenix_inject_exofs_crash_mid_epoch, phoenix_inject_kernel_a_deadlock,
    phoenix_inject_kernel_a_panic, phoenix_inject_kernel_a_text_corrupt,
    phoenix_inject_strate1_cold_kill,
};
pub use stall::phoenix_inject_ap_stall_freeze;
pub(crate) use stall::{consume_ap_stall_for_slot, take_controlled_ap_stall_occurred};
pub use stress::{
    phoenix_inject_crypto_aead_nonce_verify, phoenix_inject_exoveil_and_p0_stress,
    phoenix_inject_irq_storm_and_masked_since,
};

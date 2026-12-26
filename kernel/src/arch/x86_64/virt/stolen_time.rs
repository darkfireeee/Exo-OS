//! # arch/x86_64/virt/stolen_time.rs — Time stolen by the hypervisor
//!
//! "Stolen time" is CPU time consumed by the hypervisor or other
//! VMs while this VM was supposed to be executing.
//!
//! ## KVM Steal Time
//! KVM implements this via a per-page shared structure (MSR_KVM_STEAL_TIME).
//! The VM reads `steal` (u64, accumulated nanoseconds) to estimate hypervisor overhead.

use crate::scheduler::smp::topology::MAX_CPUS;

/// Size of KVM stolen-time table.
///
/// Aligned with the canonical scheduler value to avoid any silent
/// divergence between per-CPU tables.
const STOLEN_TIME_MAX_CPUS: usize = MAX_CPUS;
const _: () = assert!(
    STOLEN_TIME_MAX_CPUS >= MAX_CPUS,
    "STOLEN_TIME_MAX_CPUS doit rester >= MAX_CPUS canonique"
);

//! # arch/x86_64/virt — Hypervisor detection and support
//!
//! Detects if Exo-OS is running under a hypervisor (VMware, KVM, Hyper-V, Xen...)
//! and adapts behavior accordingly (APIC, TSC, stolen memory).

pub mod detect;
pub mod stolen_time;

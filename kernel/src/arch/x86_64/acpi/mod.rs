//! # arch/x86_64/acpi — ACPI (Advanced Configuration and Power Interface)
//!
//! Minimal ACPI table parser required for kernel startup:
//! - RSDP → XSDT/RSDT
//! - MADT (SMP topology, LAPIC IDs, IOAPIC)
//! - HPET (High Precision Event Timer)
//! - PM Timer (ACPI power management timer)
//! - Values that switch the machine off

pub mod hpet;
pub mod madt;
pub mod parser;
pub mod pm_timer;
pub mod sleep;

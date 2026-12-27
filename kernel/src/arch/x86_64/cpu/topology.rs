//! # cpu/topology.rs — CPU Topology (Cores, HT, NUMA)
//!
//! Detects physical system topology via CPUID and ACPI.
//! Structure: Package → Core → Thread (SMT)
//!
//! Supports up to 256 logical CPUs (MAX_CPUS).

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of supported logical CPUs
pub const MAX_CPUS: usize = 256;

// ── CPU Identifiers ──────────────────────────────────────────────────────────

/// Logical CPU identifier (0-based, assigned by the OS)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CpuId(pub u32);

// ── Accessors ────────────────────────────────────────────────────────────────

/// Returns the current logical CPU identifier.
///
/// RDTSCP is not guaranteed under QEMU/TCG. The kernel's stable path is the
/// per-CPU GS slot, maintained by SMP initialization and syscall/IRQ stubs.
#[inline(always)]
pub fn current_cpu_id() -> CpuId {
    CpuId(crate::arch::x86_64::smp::percpu::current_cpu_id())
}

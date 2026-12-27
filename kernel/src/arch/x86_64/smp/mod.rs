//! # arch/x86_64/smp — Symmetric Multi-Processing
//!
//! Application Processor (AP) startup and per-CPU data.
//!
//! ## SMP Boot Sequence
//! 1. BSP parses MADT → list of APIC IDs
//! 2. BSP writes the trampoline into low memory (< 1 MB)
//! 3. BSP sends INIT + SIPI × 2 to each AP
//! 4. AP executes the trampoline (real mode → protected → 64-bit)
//! 5. AP calls `ap_entry()` — initializes GDT, IDT, TSS, LAPIC, FPU
//! 6. AP marks itself "online" and enters the scheduler idle loop

pub mod hotplug;
pub mod init;
pub mod kernel_lock;
pub mod percpu;
pub mod ready;

pub use init::{smp_boot_complete, smp_cpu_count};
pub use percpu::per_cpu;

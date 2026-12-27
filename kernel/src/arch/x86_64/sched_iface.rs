// kernel/src/arch/x86_64/sched_iface.rs
//
// ═════════════════════════════════════════════════════════════════════════════
// ARCHITECTURE ↔ SCHEDULER BRIDGE — x86_64 (C ABI exports)
// ═════════════════════════════════════════════════════════════════════════════
//
// ## Role
//
// This module exports the `#[no_mangle] extern "C"` functions expected by
// `scheduler/` via `extern "C"` FFI. It constitutes the only coupling point
// between layers:
//
//   arch/ (cross-cutting, can call any layer)
//        ↓ C ABI exports
//   scheduler/ (Layer 1 — CANNOT import arch/ directly, uses FFI)
//
// ## Exported Functions
//
//   arch_send_reschedule_ipi(target_cpu: u32)
//       Sends a reschedule IPI to logical CPU `target_cpu`.
//       Used by `scheduler::smp::migration` to trigger a reschedule
//       on the destination CPU after thread migration.
//
// ## Rules (DOC3)
//   SCHED-01: scheduler/ is Layer 1 — cannot import arch/ directly.
//   The FFI bridge here preserves this separation.
//
// ## Synchronization with scheduler/
//   If a signature changes here → update simultaneously:
//     scheduler/smp/migration.rs    (arch_send_reschedule_ipi)
// ═════════════════════════════════════════════════════════════════════════════

use super::apic;
use super::smp::percpu;

// ASM context switch — embedded via global_asm! under arch/x86_64/ so
// scheduler/core/switch.rs keeps zero raw assembly while preserving its FPU
// save/restore orchestration (`scheduler-switch-fpu-state`).
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    include_str!("../../scheduler/asm/switch_asm.s"),
    options(att_syntax)
);

// ─────────────────────────────────────────────────────────────────────────────
// arch_send_reschedule_ipi — C ABI export
// ─────────────────────────────────────────────────────────────────────────────

/// Sends a reschedule IPI to logical CPU `target_cpu`.
///
/// Sequence:
/// 1. Read target CPU's LAPIC ID in `PER_CPU_TABLE[target_cpu]`.
/// 2. Call `apic::ipi::send_ipi_reschedule(lapic_id)`.
///
/// ## Safety Rule
/// Do nothing if `target_cpu >= MAX_CPUS` or if CPU is not online.
/// Do not send an IPI to self (the scheduler already checks this condition,
/// but added here as defense-in-depth).
///
/// ## Caller
/// `scheduler::smp::migration::request_migration()` — triggers reschedule
/// on destination CPU after enqueuing migration.
///
/// # Safety
/// Called by the scheduler upon thread migration request.
#[no_mangle]
pub unsafe extern "C" fn arch_send_reschedule_ipi(target_cpu: u32) {
    // Upper bound: do not access outside table
    if target_cpu as usize >= percpu::MAX_CPUS {
        return;
    }

    // Read per-CPU data of target CPU
    let cpu_data = percpu::per_cpu(target_cpu as usize);

    // Check that CPU is online
    if !cpu_data.online {
        return;
    }

    // Avoid self-IPI (unnecessary and can cause latency on certain APICs)
    let local_id = percpu::current_cpu_id();
    if target_cpu == local_id {
        return;
    }

    let lapic_id = cpu_data.lapic_id as u32;

    // Send reschedule IPI (see arch/x86_64/apic/ipi.rs)
    apic::ipi::send_ipi_reschedule(lapic_id);
}


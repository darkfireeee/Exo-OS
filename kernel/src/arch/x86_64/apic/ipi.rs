//! # arch/x86_64/apic/ipi.rs — Inter-Processor Interrupts
//!
//! Sending IPIs to other CPUs for SMP synchronization.
//!
//! ## IPI Vectors (defined in idt.rs)
//! - 0xE0 `VEC_IPI_RESCHEDULE`: force a reschedule
//! - 0xE1 `VEC_IPI_WAKEUP`: wake up a thread on a CPU
//! - 0xE2 `VEC_IPI_TLB_SHOOTDOWN`: invalidate a TLB page
//! - 0xE3 `VEC_IPI_CPU_HOTPLUG`: CPU hotplug notification
//! - 0xFE `VEC_IPI_PANIC`: emergency stop (broadcast)
//!
//! ## Routing
//! Delegated to x2APIC (MSR ICR) or xAPIC (MMIO ICR) according to active mode.

use super::super::idt::{
    VEC_IPI_PANIC, VEC_IPI_RESCHEDULE, VEC_IPI_WAKEUP,
};

// ── Generic IPI Send ──────────────────────────────────────────────────────────

/// Sends an IPI to a specific APIC ID (auto-selection xAPIC/x2APIC)
#[inline]
fn send_ipi_to(dest_apic_id: u32, vector: u8) {
    if super::is_x2apic() {
        super::x2apic::send_ipi_x2apic(dest_apic_id, vector, 0);
    } else {
        super::local_apic::send_ipi(dest_apic_id as u8, vector, super::local_apic::ICR_DM_FIXED);
    }
}

/// Sends an NMI to a target CPU. Unlike the other IPIs, `cli` on the target does not block it.
pub fn send_ipi_nmi(dest_apic_id: u32) {
    let mode = super::local_apic::ICR_DM_NMI;
    if super::is_x2apic() {
        super::x2apic::send_ipi_x2apic(dest_apic_id, 0, mode as u64);
    } else {
        super::local_apic::send_ipi(dest_apic_id as u8, 0, mode);
    }
}

/// Broadcasts IPI to all CPUs EXCEPT self
#[inline]
fn broadcast_ipi_except_self(vector: u8) {
    if super::is_x2apic() {
        super::x2apic::broadcast_ipi_except_self_x2apic(vector);
    } else {
        super::local_apic::broadcast_ipi_except_self(vector);
    }
}

// ── Specialized IPIs ─────────────────────────────────────────────────────────

/// Sends a wakeup IPI to a target CPU (to wake up a thread)
///
/// Used by `scheduler::smp::wakeup::wake_cpu()`.
pub fn send_ipi_wakeup(dest_apic_id: u32) {
    send_ipi_to(dest_apic_id, VEC_IPI_WAKEUP);
}

/// Sends a reschedule IPI to a target CPU (SMP preemption)
///
/// Used by `scheduler::smp::preempt::kick_cpu()`.
pub fn send_ipi_reschedule(dest_apic_id: u32) {
    send_ipi_to(dest_apic_id, VEC_IPI_RESCHEDULE);
}

/// Broadcasts panic IPI to all CPUs (emergency stop)
///
/// Called during a kernel panic to stop all APs immediately.
/// **Do NOT call from an IPI handler.**
pub fn broadcast_ipi_panic() {
    broadcast_ipi_except_self(VEC_IPI_PANIC);
}

/// Stops all the other processors, wherever they are: they wait for a start, as when the machine was turned on.
pub fn stop_the_others() {
    let me = super::super::smp::percpu::current_cpu_id();
    for cpu in (0..super::super::smp::init::smp_cpu_count()).filter(|&cpu| cpu != me) {
        send_init_ipi(super::super::smp::percpu::per_cpu(cpu as usize).lapic_id as u8);
    }
}

/// Sends INIT IPI to an AP (SMP startup sequence)
///
/// Delegated to `local_apic::send_init_ipi()`.
pub fn send_init_ipi(dest_apic_id: u8) {
    super::local_apic::send_init_ipi(dest_apic_id);
}

/// Sends STARTUP IPI (SIPI) to an AP
///
/// `page` = 4K page number of startup vector (trampoline).
/// E.g.: trampoline at 0x6000 → page = 6.
pub fn send_startup_ipi(dest_apic_id: u8, trampoline_page: u8) {
    super::local_apic::send_startup_ipi(dest_apic_id, trampoline_page);
}

// ── Instrumentation ───────────────────────────────────────────────────────────


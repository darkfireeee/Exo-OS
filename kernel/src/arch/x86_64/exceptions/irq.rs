#![allow(unused_imports, dead_code, clippy::missing_safety_doc)]
use super::frame::*;
use core::sync::atomic::Ordering;
use crate::arch::x86_64::smp::kernel_lock::{kernel_lock_enter, kernel_lock_leave};
use crate::arch::x86_64::smp::percpu::InterruptScope;
use crate::scheduler::timer::tick;

/// # Safety
/// `frame` must be a valid pointer to an ExceptionFrame allocated by the ASM stub.
#[inline(always)]
pub unsafe fn do_irq_generic(frame: *mut ExceptionFrame, vector: u8) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    let scope = InterruptScope::enter();

    // Routing towards GI-03 architecture
    crate::arch::x86_64::irq::routing::dispatch_irq(vector, None);
    drop(scope);

    // Preserve same userspace return semantics as other handlers.
    if frame.from_userspace() {
        exception_return_to_user(frame);
    }
}

macro_rules! define_generic_irq_handler {
    ($name:ident, $vector:expr) => {
        #[no_mangle]
        pub unsafe extern "C" fn $name(frame: *mut ExceptionFrame) {
            do_irq_generic(frame, $vector);
        }
    };
}

define_generic_irq_handler!(do_irq_1, 33);
define_generic_irq_handler!(do_irq_2, 34);
define_generic_irq_handler!(do_irq_3, 35);
define_generic_irq_handler!(do_irq_4, 36);
define_generic_irq_handler!(do_irq_5, 37);
define_generic_irq_handler!(do_irq_6, 38);
define_generic_irq_handler!(do_irq_7, 39);
define_generic_irq_handler!(do_irq_8, 40);
define_generic_irq_handler!(do_irq_9, 41);
define_generic_irq_handler!(do_irq_10, 42);
define_generic_irq_handler!(do_irq_11, 43);
define_generic_irq_handler!(do_irq_12, 44);
define_generic_irq_handler!(do_irq_13, 45);
define_generic_irq_handler!(do_irq_14, 46);
define_generic_irq_handler!(do_irq_15, 47);

/// For the handlers whose stub does not take the kernel, and that have taken it themselves.
///
/// Interrupts must be off, and stay so until the interrupted code goes on.
#[inline]
pub fn leave_if_entered(has_entered: bool) {
    if has_entered {
        kernel_lock_leave();
    }
}

/// Timer IRQ handler (vector 32, APIC timer)
///
/// The kernel is only taken if something is left to do: with many processors, their ticks would keep each other waiting.
#[no_mangle]
pub unsafe extern "C" fn do_irq_timer(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    let scope = InterruptScope::enter();

    // 1. APIC EOI — acknowledged first to minimize APIC latency.
    // SAFETY: LAPIC initialized before timer IRQs are enabled.
    crate::arch::x86_64::apic::eoi();

    if crate::arch::x86_64::apic::local_apic::lapic_timer_owner()
        == crate::arch::x86_64::apic::local_apic::LapicTimerOwner::ExoNmiWatchdog
    {
        let has_entered = kernel_lock_enter();
        crate::security::exonmi::tick();
        leave_if_entered(has_entered);
        return;
    }

    let cpu_id = current_cpu_id_checked();

    crate::arch::x86_64::apic::local_apic::rearm_scheduler_timer_tick();

    // 2. The time of the thread that runs here, and whether more has to be done.
    let current = current_tcb_raw_checked() as *const crate::scheduler::core::task::ThreadControlBlock;
    // SAFETY: interrupts are off, and the current thread is alive.
    let rest = unsafe { tick::own_tick(cpu_id, current) };
    let mut has_entered = false;
    if !rest.is_empty() {
        has_entered = kernel_lock_enter();
        // SAFETY: as above. The processor is alone in the kernel: it was already, or has just entered it. One that shares
        // it has its interrupts off.
        unsafe { tick::rest_of_tick(cpu_id, rest) };
    }
    drop(scope);
    crate::exophoenix::stall_watch::on_tick(cpu_id, frame);

    // 3. If returning to Ring 3: check preemption + signals.
    leave_if_entered(return_to_user_from_interrupt(frame, has_entered));
}

/// Spurious IRQ handler (vector 0xFF)
///
/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_irq_spurious(_frame: *mut ExceptionFrame) {
    // Spurious IRQ: do NOT send EOI (it is a phantom interrupt)
}

// ── IPI Handlers ──────────────────────────────────────────────────────────────

/// Thread wakeup IPI
///
/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_ipi_wakeup(_frame: *mut ExceptionFrame) {
    let _scope = InterruptScope::enter();
    // Nothing else to do: see `do_ipi_reschedule`.
    // Local APIC EOI — acknowledge IPI before interrupt return.
    // SAFETY: LAPIC initialized prior to any SMP IPI.
    crate::arch::x86_64::apic::eoi();
}

/// Reschedule IPI
///
/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_ipi_reschedule(frame: *mut ExceptionFrame) {
    // SAFETY: identical to do_divide_error — valid pointer passed by ASM stub.
    let frame = unsafe { &mut *frame };
    let scope = InterruptScope::enter();
    // Local APIC EOI — acknowledge IPI before interrupt return.
    // SAFETY: LAPIC initialized prior to any SMP IPI.
    crate::arch::x86_64::apic::eoi();
    drop(scope);

    // The sender has set NEED_RESCHED on the thread that ran here: the way back to user mode, or the end of `hlt`, sees
    // it. If another thread runs since, the switch is done: to ask this one as well would take from it the processor
    // that it has just been given.
    leave_if_entered(return_to_user_from_interrupt(frame, false));
}

/// TLB shootdown IPI
///
/// ## memory/ Integration (RULE TLB-01 DOC2)
/// 1. Retrieve current CPU identifier from per-CPU GS.
/// 2. Call `TLB_QUEUE.handle_remote(cpu_id)` which:
///    - Reads flush request from shared TLB queue.
///    - Executes `invlpg` or reloads CR3 according to `TlbFlushType`.
///    - Clears corresponding bit in `completed` field.
/// 3. Local APIC EOI (acknowledge interrupt).
///
/// ## Precedence Rule
/// NEVER call free_pages() before ALL CPUs have acknowledged
/// (`tlb::shootdown()` waits for acknowledgment, not this handler).
///
/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_ipi_tlb_shootdown(_frame: *mut ExceptionFrame) {
    let _scope = InterruptScope::enter();

    // Logical identifier of current CPU (0-based).
    let cpu_id = crate::arch::x86_64::smp::percpu::current_cpu_id() as u8;

    // Execute TLB flush requested by shootdown sender.
    // SAFETY: called from IRQ handler (implicit cli); TLB_QUEUE thread-safe via spinlock.
    unsafe {
        crate::memory::virt::address_space::tlb::TLB_QUEUE.handle_remote(cpu_id);
    }

    // Local APIC EOI — signals end of interrupt processing.
    // SAFETY: LAPIC initialized before any IPI; EOI is idempotent at this stage.
    crate::arch::x86_64::apic::eoi();
}

/// CPU hotplug IPI
///
/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_ipi_cpu_hotplug(_frame: *mut ExceptionFrame) {
    let _scope = InterruptScope::enter();

    // EOI before halt so BSP does not hang waiting.
    // SAFETY: LAPIC initialized before any hotplug IPI.
    crate::arch::x86_64::apic::eoi();
    // Identify this CPU and take it offline (→ ! — this CPU does not return).
    let cpu_id = crate::arch::x86_64::smp::percpu::current_cpu_id();
    // SAFETY: hotplug_cpu_halt is idempotent and -> ! (irreversible stop).
    crate::arch::x86_64::smp::hotplug::hotplug_cpu_halt(cpu_id);
}

/// Panic broadcast IPI (0xFE)
///
/// Received by all APs during a kernel panic.
/// Immediate stop without attempting to save.
///
/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_ipi_panic(_frame: *mut ExceptionFrame) {
    // SAFETY: response to a panic — irreversible halt required
    crate::arch::x86_64::halt_cpu();
}

/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_exophoenix_freeze(_frame: *mut ExceptionFrame) {
    let _scope = InterruptScope::enter();
    // SAFETY: ExoPhoenix FREEZE IPI handler in Ring 0 interrupt context.
    unsafe { crate::exophoenix::interrupts::handle_freeze_ipi() };
}

/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_exophoenix_pmc(_frame: *mut ExceptionFrame) {
    let _scope = InterruptScope::enter();
    // SAFETY: ExoPhoenix PMC snapshot IPI handler in Ring 0 interrupt context.
    unsafe { crate::exophoenix::interrupts::handle_pmc_snapshot_ipi() };
}

/// # Safety
/// Called exclusively from the interrupt ASM stub.
#[no_mangle]
pub unsafe extern "C" fn do_exophoenix_tlb(_frame: *mut ExceptionFrame) {
    let _scope = InterruptScope::enter();
    // SAFETY: ExoPhoenix TLB flush IPI handler in Ring 0 interrupt context.
    unsafe { crate::exophoenix::interrupts::handle_tlb_flush_ipi() };
}

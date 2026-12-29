//! Which thread each processor runs, and how long it has.

use super::super::preempt::MAX_CPUS;
use super::super::task::{CpuId, ThreadControlBlock};
use crate::arch::x86_64::{cpu::tsc, smp::percpu};
use core::sync::atomic::{AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// "Current thread" pointer per CPU — updated on each context switch
// ─────────────────────────────────────────────────────────────────────────────

/// Cross-CPU array: publishes the current TCB of each CPU after a switch.
///
/// Contract:
/// - local read: prefer `percpu::read_current_tcb()` via GS:[0x20]
/// - remote read: use this array with Release/Acquire pair
/// - publication: performed AFTER updating local GS slots
pub static CURRENT_THREAD_PER_CPU: [AtomicUsize; MAX_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_CPUS];

/// Monotonic per-CPU TSC timestamp used to charge elapsed CFS `vruntime` on ticks,
/// yields, and switches without double-counting.
pub(super) static LAST_VRUNTIME_TSC: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];

/// The most that one count can cost to a thread. The clock ticks every millisecond, and long system calls make room
/// (`room.rs`): more than that is a processor that was stopped from outside, as by a computer that sleeps with a virtual
/// machine. The thread that was there did not run either: charged for it, it would wait as long for each of the others.
const MOST_AT_ONCE_NS: u64 = 50_000_000;

/// What a thread has to pay for the time between two values of the TSC. A clock that goes back costs nothing.
fn price_of(from_tsc: u64, to_tsc: u64) -> u64 {
    tsc::tsc_cycles_to_ns(to_tsc.saturating_sub(from_tsc)).min(MOST_AT_ONCE_NS)
}

/// Charges elapsed CPU time since the last vruntime update on `cpu_idx` to `tcb`.
#[inline]
pub fn account_running_vruntime(cpu_idx: usize, tcb: &ThreadControlBlock) {
    let idx = cpu_idx.min(MAX_CPUS - 1);
    let now_tsc = tsc::read_tsc();
    let prev_tsc = LAST_VRUNTIME_TSC[idx].swap(now_tsc, Ordering::AcqRel);
    if prev_tsc != 0 && !tcb.is_idle() && tcb.policy.is_fair() {
        tcb.advance_vruntime(price_of(prev_tsc, now_tsc), tcb.weight());
    }
}

/// Whether `cpu` runs this thread.
pub fn runs_on(cpu: u32, thread: *const ThreadControlBlock) -> bool {
    CURRENT_THREAD_PER_CPU.get(cpu as usize).is_some_and(|current| current.load(Ordering::Acquire) == thread as usize)
}

/// Time that a thread has had on processors, that of now included.
pub fn time_used_ns(thread: &ThreadControlBlock) -> u64 {
    let before = thread.run_time_acc.load(Ordering::Relaxed);
    let cpu = thread.current_cpu().0 as usize;
    let runs_now = CURRENT_THREAD_PER_CPU.get(cpu).is_some_and(|current| current.load(Ordering::Acquire) == core::ptr::from_ref(thread) as usize);
    // One that switches meanwhile makes this a little wrong.
    let since = if runs_now { percpu::per_cpu(cpu).last_switch_tsc } else { 0 };
    if since == 0 { before } else { before + tsc::tsc_cycles_to_ns(tsc::read_tsc().saturating_sub(since)) }
}

/// Optional hook called on the outgoing thread before state transition.
///
/// Upper layers install it at boot; scheduler only keeps a
/// function pointer to avoid a direct dependency on security/.
pub type ContextSwitchOutHook = fn(&ThreadControlBlock);

#[link_section = ".data.settled"]
pub(super) static CONTEXT_SWITCH_OUT_HOOK: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn install_context_switch_out_hook(hook: ContextSwitchOutHook) {
    CONTEXT_SWITCH_OUT_HOOK.store(hook as usize, Ordering::Release);
}

/// Returns raw pointer to current thread's TCB on this CPU.
///
/// Reads canonical per-CPU slot `gs:[0x20]` initialized by `percpu::set_current_tcb()`.
///
/// # Safety
/// The pointer is non-null if scheduler is initialized and a thread is running.
#[inline]
pub fn current_thread_raw() -> *mut ThreadControlBlock {
    // BUG-C2A FIX: read from per-CPU gs:[0x20], not index 0.
    // During early boot phases, the GS slot may still be null while canonical
    // cross-CPU publication has already occurred.
    // We then fall back to CURRENT_THREAD_PER_CPU[cpu] to avoid false null
    // during BSP/AP seam.
    // SAFETY: read_current_tcb() reads TCB pointer from gs:[0x20] of current CPU
    // via Ring 0 MSR/segment access. No dereference here — we only convert the
    // published pointer to usize to test for null.
    let gs_tcb = unsafe { crate::arch::x86_64::smp::percpu::read_current_tcb() as usize };
    if gs_tcb != 0 {
        return gs_tcb as *mut ThreadControlBlock;
    }

    let cpu_id = percpu::current_cpu_id() as usize;
    if cpu_id >= MAX_CPUS {
        return core::ptr::null_mut();
    }

    CURRENT_THREAD_PER_CPU[cpu_id].load(Ordering::Acquire) as *mut ThreadControlBlock
}

/// Gives a thread that has never run to `cpu`, on behalf of the current one.
///
/// # Safety
/// `tcb` is alive, belongs to nobody else yet, and stays on `cpu`; no run queue is locked.
pub unsafe fn start_thread(cpu: CpuId, tcb: core::ptr::NonNull<ThreadControlBlock>) {
    // SAFETY: the current thread, if there is one, is alive.
    let current = unsafe { current_thread_raw().as_ref() };
    let parent = current.filter(|current| current.current_cpu() == cpu && !current.is_idle());
    // SAFETY: caller's contract.
    unsafe {
        super::super::runqueue::run_queue(cpu).enqueue_new(tcb, parent);
        notify_cpu_reschedule(cpu.0 as usize);
    }
}

/// Marks `target_cpu`'s current thread for preemption and triggers a reschedule
/// IPI when `target_cpu` is a remote CPU.
///
/// # Safety
/// Caller must ensure scheduler per-CPU state is initialized.
pub unsafe fn notify_cpu_reschedule(target_cpu: usize) {
    if target_cpu >= MAX_CPUS {
        return;
    }
    let local_cpu = percpu::current_cpu_id() as usize;
    if local_cpu == target_cpu {
        let current = current_thread_raw();
        if !current.is_null() {
            (&*current).request_preemption();
        }
    } else {
        let target_tcb =
            CURRENT_THREAD_PER_CPU[target_cpu].load(Ordering::Acquire) as *mut ThreadControlBlock;
        if !target_tcb.is_null() {
            (&*target_tcb).request_preemption();
        }
        extern "C" {
            fn arch_send_reschedule_ipi(target_cpu: u32);
        }
        arch_send_reschedule_ipi(target_cpu as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A computer that sleeps for an hour with its virtual machine, or that gives an older clock back to it.
    #[test]
    fn nobody_pays_for_the_time_when_the_machine_was_stopped() {
        let ns = tsc::tsc_cycles_to_ns(3_000_000);
        assert_eq!(price_of(1_000, 3_001_000), ns);
        assert_eq!(price_of(1_000, 1_000 + (3_600 << 32)), MOST_AT_ONCE_NS);
        assert_eq!(price_of(1_000, 999), 0);
    }
}

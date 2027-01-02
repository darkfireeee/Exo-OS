// kernel/src/scheduler/core/switch.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// CONTEXT SWITCH — Dispatch to switch_asm.s (Exo-OS Scheduler · Layer 1)
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULES (GI-02 + Fixes):
//   RULE SWITCH-01: check_signal_pending() READS only — never delivers
//   RULE SWITCH-02: Lazy FPU BEFORE switch, CR0.TS=1 BEFORE ASM (TLA-01)
//   RULE SIGNAL-01: scheduler/ DOES NOT know process::signal::*
//                   It only reads the AtomicBool signal_pending flag of the TCB
//   RULE SWITCH-ASM: switch_asm.s saves rbx,rbp,r12-r15 ONLY (V7-C-02)
//                    NO MXCSR/FCW — handled by XSAVE/XRSTOR in fpu/
//                    CR3 switched in switch_asm BEFORE restoring registers (KPTI)
//   CORR-11: FS/GS base saved via rdmsr/wrmsr in context_switch()
//   V7-C-03: TSS.RSP0 updated after each switch (otherwise IRQ on wrong stack)
//   NO-ALLOC ZONE: no recurring allocation in this hot path
//                  (shadow KPTI made with the thread)
// ═══════════════════════════════════════════════════════════════════════════════

mod choose;
mod current;
mod room;
mod wait;

pub use choose::{
    cooperative_reschedule, let_interrupts_in, maybe_yield_kthread, schedule_current_if_needed,
    schedule_idle_cpu_once, schedule_yield,
};
pub use current::{
    runs_on,
    CURRENT_THREAD_PER_CPU, ContextSwitchOutHook, account_running_vruntime, current_thread_raw,
    install_context_switch_out_hook, notify_cpu_reschedule, start_thread, time_used_ns,
};
pub use room::make_room;
pub use wait::{block_current_thread, finish_preblock_wake, schedule_block};

use super::preempt::MAX_CPUS;
use super::task::{CpuId, TaskState, ThreadControlBlock};
use crate::arch::x86_64::{
    cpu::{
        features::cpu_features_or_none,
        msr::{
            self, MSR_FS_BASE, MSR_IA32_PL0_SSP, MSR_IA32_PRED_CMD, MSR_KERNEL_GS_BASE,
            PRED_CMD_IBPB,
        },
        tsc,
    },
    smp::percpu,
    tss,
};
use crate::scheduler::fpu;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use current::{CONTEXT_SWITCH_OUT_HOOK, LAST_VRUNTIME_TSC};

#[cfg(all(target_arch = "x86_64", debug_assertions))]
#[inline]
fn idle_sched_trace(_message: &[u8]) {
    // Debug tracing disabled to avoid terminal flood
}

#[cfg(not(all(target_arch = "x86_64", debug_assertions)))]
#[inline]
fn idle_sched_trace(_message: &[u8]) {}

// ─────────────────────────────────────────────────────────────────────────────
// FFI to context switch ASM
// ─────────────────────────────────────────────────────────────────────────────

extern "C" {
    /// Full ASM context switch.
    ///
    /// Saves/restores only ABI callee-saved registers (rbx, rbp, r12-r15)
    /// and outgoing thread kernel stack. FPU state (XSAVE/XRSTOR, including
    /// MXCSR and x87 FCW) is handled by `scheduler::fpu`.
    /// CR3 is switched if `new_cr3 != 0`.
    ///
    /// # Arguments (System V ABI)
    /// - `old_kernel_rsp`: `*mut u64` pointing to outgoing thread's `TCB::kstack_ptr`
    /// - `new_kernel_rsp`: value of incoming thread's `TCB::kstack_ptr`
    /// - `new_cr3`: CR3 register of incoming thread (0 = no CR3 switch)
    fn context_switch_asm(old_kernel_rsp: *mut u64, new_kernel_rsp: u64, new_cr3: u64);
}

// ─────────────────────────────────────────────────────────────────────────────
// context_switch() — Rust entry point for switch
// ─────────────────────────────────────────────────────────────────────────────

/// Performs context switch from `prev` to `next`.
///
/// # Sequence (Full GI-02)
/// 1. Lazy FPU: if `prev` used FPU -> XSAVE (without touching MXCSR/FCW V7-C-02).
/// 2. Restore incoming FPU/SIMD state and keep CR0.TS clear for Ring 3.
/// 3. Save PKRS (Intel PKS).
/// 4. Save CET PL0_SSP if shadow stack active.
/// 5. Save FS.base and user_gs_base via rdmsr (CORR-11).
/// 6. Mark `prev` -> Runnable.
/// 7. Compute `next_cr3` and account for runtime of `prev`.
/// 8. Call `context_switch_asm(prev_rsp_ptr, next_rsp, next_cr3)`.
///    ASM saves/restores 6 callee-saved GPRs. CR3 switched if different.
/// 9. Restore PKRS of `next`.
/// 10. Restore CET PL0_SSP of `next` if shadow stack active.
/// 11. Mark `next` -> Running, then update kernel stack/TSS.RSP0.
/// 12. Restore FS.base then user_gs_base, finally publish GS current_tcb.
///
/// # Safety
/// - Called with preemption disabled (IrqGuard or PreemptGuard).
/// - `prev` and `next` MUST be valid pointers.
///
/// # ABSOLUTE RULE
/// This function MUST NEVER call `process::signal::*`.
/// It only reads `signal_pending` via `check_signal_pending()`.
pub unsafe fn context_switch(prev: &mut ThreadControlBlock, next: &mut ThreadControlBlock) {
    #[cfg(target_arch = "x86_64")]
    crate::arch::x86_64::smp::kernel_lock::must_be_alone();
    if crate::exophoenix::heritage::is_at_work() {
        // Nobody runs any more: what this kernel was writing would wait for ever.
        crate::exophoenix::heritage::say_that_it_is_cut("une attente", 0);
        crate::exophoenix::spare::take_over();
    }
    // With wrong tables, not even the code that deals with a fault could be read.
    assert!(next.cr3_phys == 0 || crate::memory::virt::address_space::has_the_kernel(next.cr3_phys), "the next thread has no memory");
    let cpu_idx = percpu::current_cpu_id() as usize;
    UNDER_WAY[cpu_idx].begin(prev, next);
    // It gives its place now: asked for before it fell asleep, it would give it once more as soon as it is back.
    let _ = prev.take_need_resched();
    let features = cpu_features_or_none();
    let has_pks = features.is_some_and(|cpu| cpu.has_pks());
    let has_cet_ss = features.is_some_and(|cpu| cpu.has_cet_ss());
    // FIX-IBPB (Security_Audit_Passe2 §B-01): IBPB (Indirect Branch Predictor Barrier)
    // must be issued during cross-process context switch to prevent Spectre v2.
    // Gated on:
    //   1. CPU supporting IBPB (has_ibpb via CPUID SPEC_CTRL or IBPB_AMD)
    //   2. Process change (prev.pid != next.pid) — intra-process switches
    //      (threads of the same process) do not need IBPB.
    //   3. Ring 3 processes only (pid != 0; kthreads share Ring 0 BTB).
    let ibpb_needed =
        features.is_some_and(|cpu| cpu.has_ibpb()) && prev.pid != next.pid && next.pid.0 != 0;
    if ibpb_needed {
        // SAFETY: MSR_IA32_PRED_CMD (0x49) is guaranteed present by has_ibpb().
        // Write is atomic and visible on local CPU only.
        // PRED_CMD_IBPB (bit 0) flushes indirect branch predictor.
        unsafe { msr::write_msr(MSR_IA32_PRED_CMD, PRED_CMD_IBPB) };
    }

    // ── Step 1: outgoing thread FPU/SIMD save ────────────────────────────────
    // Ring 3 Rust binaries use SSE for struct copying even without explicit floats.
    // A lazy mode relying on #NM makes the initial shell fragile;
    // therefore we save/restore upon switch.
    if prev.fpu_loaded() {
        fpu::save_restore::xsave_current(prev);
    }
    prev.set_fpu_loaded(false);
    // SAFETY: Ring 0, preemption disabled (contract of context_switch, unsafe fn).
    // cr0_clear_ts() clears CR0.TS to enable SSE/AVX; xrstor_for(next)
    // restores FPU state of `next` from its aligned per-thread XSAVE area.
    unsafe {
        if next.is_kthread() || next.fpu_state_ptr == 0 {
            fpu::lazy::cr0_set_ts();
            next.set_fpu_loaded(false);
        } else {
            fpu::lazy::cr0_clear_ts();
            fpu::save_restore::xrstor_for(next);
        }
    }

    // ── Step 3: Save PKRS (S6) if CPU supports PKS ─────────────────────────
    if has_pks {
        // SAFETY: Ring 0 MSR access, capability verified via CPUID.
        prev.pkrs = unsafe { msr::read_msr(msr::MSR_IA32_PKRS) as u32 };
    }

    // ── Step 4: Save MSR_IA32_PL0_SSP if CET Shadow Stack active ────────────
    //
    // Intel SDM Vol.1 §8.3.3: in software task switch mode, saving the
    // Shadow Stack Pointer is kernel responsibility. If CET is inactive,
    // MSR 0x6A4 does not exist -> short-circuit via has_cet_ss().
    if has_cet_ss {
        // SAFETY: MSR 0x6A4 exists if has_cet_ss() == true. Ring 0.
        let ssp = unsafe { msr::read_msr(MSR_IA32_PL0_SSP) };
        prev.set_pl0_ssp(ssp);
    }

    // ── Step 5: Save outgoing thread FS/GS base (CORR-11) ───────────────────
    //
    // In Ring 0 -> SWAPGS executed on kernel entry.
    //   MSR_FS_BASE        (0xC0000100) = current FS.base (prev userspace TLS)
    //   MSR_KERNEL_GS_BASE (0xC0000102) = shadow GS.base (prev userspace value)
    //     [current GS.base (0xC0000101) = per-CPU kernel data — do not save]
    //
    // SILENT ERROR S-06: saving 0xC0000101 instead of 0xC0000102
    //   -> Ring 3 TLS corrupted after each context switch between different threads.
    //
    // SAFETY: rdmsr in Ring 0 on valid and supported MSRs (x86_64 required).
    prev.fs_base = unsafe { msr::read_msr(MSR_FS_BASE) };
    prev.user_gs_base = unsafe { msr::read_msr(MSR_KERNEL_GS_BASE) };
    prev.held_end = percpu::held_end();
    prev.landing = percpu::landing();
    UNDER_WAY[cpu_idx].is_saved.store(true, Ordering::Release);

    let hook = CONTEXT_SWITCH_OUT_HOOK.load(Ordering::Acquire);
    if hook != 0 {
        // SAFETY: hook != 0 guarantees a valid function pointer was published
        // via install_context_switch_out_hook() (signature ContextSwitchOutHook).
        // usize -> fn pointer transmutation is sound because address originates
        // from a `fn` of the same ABI stored atomically.
        let hook_fn: ContextSwitchOutHook = unsafe { core::mem::transmute(hook) };
        hook_fn(prev);
    }

    // ── Step 6: State transition of prev ────────────────────────────────────
    // If outgoing thread was Running -> becomes Runnable (will be re-enqueued).
    // If it was in a blocking state (Sleeping, Uninterruptible) -> leave unchanged.
    let prev_state = prev.state();
    if prev_state == TaskState::Running {
        prev.set_state(TaskState::Runnable);
    }

    // ── Step 7: prepare CR3 + runtime, then Step 8: ASM context switch ──────
    // FIX-CR3-RESYNC: ALWAYS reload target thread CR3 (if it has one,
    // i.e. user thread). The old optimization "skip if prev.cr3 == next.cr3"
    // assumed hardware CR3 was already prev.cr3_phys — false once a path
    // (execve/handoff/fork-trampoline) changes hardware CR3 without going through
    // this switch. Observed result: init (PID 1) ran on a CR3 != its
    // `tcb.cr3_phys`, so demand-paging mapped into wrong table ->
    // #PF instruction-fetch loop. `tcb.cr3_phys` is the ground truth
    // (updated by execve); hardware must follow on each switch.
    // A thread of the kernel has no table of its own: it takes the one of the kernel rather than keep
    // the one of the former program, that another processor could free.
    // new_cr3 == 0 => ASM does not reload (before the memory is ready).
    let new_cr3 = match next.cr3_phys {
        0 => crate::memory::virt::address_space::KERNEL_AS.pml4_phys().as_u64(),
        own => own,
    };
    if new_cr3 != 0 {
        crate::memory::virt::address_space::note_root(cpu_idx, new_cr3);
    }

    // Account for actual time spent in Running by `prev`.
    let now_tsc = tsc::read_tsc();
    if cpu_idx < MAX_CPUS {
        // SAFETY: cpu_idx < MAX_CPUS bounds access to static per-CPU array;
        // each core writes only its own slot (no cross-CPU mutable sharing), so
        // &mut is exclusive on this CPU. Preemption disabled.
        let cpu_data = unsafe { percpu::per_cpu_mut(cpu_idx) };
        let last = cpu_data.last_switch_tsc;
        if last != 0 {
            let delta_ns = tsc::tsc_cycles_to_ns(now_tsc.saturating_sub(last));
            prev.run_time_acc.fetch_add(delta_ns, Ordering::Relaxed);
        }
        account_running_vruntime(cpu_idx, prev);
    }

    // SAFETY: caller's contract.
    unsafe { make_current(next, cpu_idx, has_pks, has_cet_ss) };

    // SAFETY: prev.kstack_ptr and next.kstack_ptr point to valid kernel stacks,
    // allocated at boot and never freed during thread lifetime.
    // context_switch_asm guarantees complete save of ABI callee-saved registers.
    if next.is_kthread() {
        idle_sched_trace(b"context_switch: ->kthread\n");
    }

    UNDER_WAY[cpu_idx].end();
    context_switch_asm(&mut prev.kstack_ptr as *mut u64, next.kstack_ptr, new_cr3);
}

/// A change of thread that has begun: a fault in the middle of it is neither that of the one that leaves, nor of the other.
struct UnderWay {
    /// 0: none.
    prev: AtomicUsize,
    next: AtomicUsize,
    /// What the processor had of `prev` is in its record.
    is_saved: AtomicBool,
}

static UNDER_WAY: [UnderWay; MAX_CPUS] =
    [const { UnderWay { prev: AtomicUsize::new(0), next: AtomicUsize::new(0), is_saved: AtomicBool::new(false) } }; MAX_CPUS];

impl UnderWay {
    fn begin(&self, prev: &mut ThreadControlBlock, next: &mut ThreadControlBlock) {
        self.is_saved.store(false, Ordering::Relaxed);
        self.next.store(core::ptr::from_mut(next) as usize, Ordering::Relaxed);
        self.prev.store(core::ptr::from_mut(prev) as usize, Ordering::Release);
    }

    fn end(&self) {
        self.prev.store(0, Ordering::Release);
    }
}

/// If the processor was changing thread, gives it back to the one that was about to leave: `Some(true)` if it was already
/// that of the other one. That one is `Runnable` again, and in no queue: whoever calls this makes them again
/// ([`make_again`]).
///
/// # Safety
/// After a fault on this processor, alone in the kernel, with its interrupts off.
///
/// [`make_again`]: super::runqueue::make_again
pub unsafe fn undo_switch() -> Option<bool> {
    let cpu_idx = percpu::current_cpu_id() as usize;
    let change = &UNDER_WAY[cpu_idx];
    let (prev, next) = (change.prev.load(Ordering::Acquire), change.next.load(Ordering::Relaxed));
    if prev == 0 {
        return None;
    }
    // SAFETY: both were alive when the change began, and nothing has run since.
    let (prev, next) = unsafe { (&mut *(prev as *mut ThreadControlBlock), &mut *(next as *mut ThreadControlBlock)) };
    let features = cpu_features_or_none();
    let is_saved = change.is_saved.load(Ordering::Acquire);
    if next.state() == TaskState::Running {
        next.set_state(TaskState::Runnable);
    }
    next.set_fpu_loaded(false);
    // SAFETY: caller's contract. What the processor has of `prev` is still there if it was not saved.
    unsafe {
        if !prev.fpu_loaded() && !prev.is_kthread() && prev.fpu_state_ptr != 0 {
            fpu::lazy::cr0_clear_ts();
            fpu::save_restore::xrstor_for(prev);
        }
        if is_saved {
            make_current(prev, cpu_idx, features.is_some_and(|cpu| cpu.has_pks()), features.is_some_and(|cpu| cpu.has_cet_ss()));
        }
    }
    prev.set_state(TaskState::Running);
    let root = match prev.cr3_phys {
        0 => crate::memory::virt::address_space::KERNEL_AS.pml4_phys().as_u64(),
        own => own,
    };
    crate::memory::virt::address_space::note_root(cpu_idx, root);
    change.end();
    Some(is_saved)
}

/// The current thread runs, whatever it was about to wait for.
///
/// # Safety
/// `thread` is the one that runs here. No queue is locked, and the queues are made again next.
pub unsafe fn stay(thread: &mut ThreadControlBlock) {
    thread.set_state(TaskState::Running);
    thread.clear_queued();
    // SAFETY: caller's contract.
    unsafe { super::runqueue::run_queue(CpuId(percpu::current_cpu_id())) }.current = Some(core::ptr::NonNull::from(thread));
}

/// Runs a thread of the kernel from its beginning, on its own stack that starts at `stack_top`.
///
/// # Safety
/// It is the current thread, and nothing that is on this stack is needed any more. `entry` never returns.
pub unsafe fn start_again(stack_top: u64, entry: u64, argument: u64) -> ! {
    // SAFETY: caller's contract. As `kthread_trampoline`.
    unsafe { crate::arch::x86_64::leave_for(stack_top, entry, argument) }
}

/// Tells this processor that `next` is the one that runs here: its stack, its registers, its program.
///
/// # Safety
/// `next` is alive, and its stack is about to be used, or is in use.
unsafe fn make_current(next: &mut ThreadControlBlock, cpu_idx: usize, has_pks: bool, has_cet_ss: bool) {
    // Publish `next` BEFORE ASM jump.
    //
    // A never-scheduled thread does not return to instruction following
    // `context_switch_asm`: its first `ret` jumps to its startup trampoline.
    // Per-CPU state must therefore already designate `next` before loading
    // its kernel stack.
    next.assign_cpu(CpuId(cpu_idx as u32));

    let next_kstack_top = next.kstack_top();

    if crate::arch::x86_64::spectre::kpti::kpti_enabled() {
        // Made with the thread. A thread of the kernel has none: it has no program to go back to.
        crate::arch::x86_64::spectre::kpti::set_current_cr3(next.cr3_phys, next.kpti_user_cr3());
    }

    if has_pks {
        // SAFETY: Ring 0 MSR access, capability verified via CPUID.
        unsafe { msr::write_msr(msr::MSR_IA32_PKRS, next.pkrs as u64) };
    }

    if has_cet_ss {
        let ssp = next.pl0_ssp();
        // SAFETY: MSR 0x6A4 exists if has_cet_ss(), Ring 0, per-thread value.
        unsafe { msr::write_msr(MSR_IA32_PL0_SSP, ssp) };
    }

    next.set_state(TaskState::Running);
    next.switch_count = next.switch_count.wrapping_add(1);

    // SAFETY: next_kstack_top is kernel stack top of `next` (allocated at
    // spawn). We publish this RSP0 in per-CPU state and TSS of current core
    // (cpu_idx < MAX_CPUS) so next Ring3->Ring0 entry uses the right stack.
    // Ring 0, preemption disabled.
    unsafe {
        percpu::set_kernel_rsp(next_kstack_top);
        tss::update_rsp0(cpu_idx, next_kstack_top);
    }

    // SAFETY: wrmsr in Ring 0 on valid and supported MSRs.
    unsafe {
        msr::write_msr(MSR_FS_BASE, next.fs_base);
        msr::write_msr(MSR_KERNEL_GS_BASE, next.user_gs_base);
    }

    // Publish only after FS then user-GS, conforming to ContextSwitch.tla.
    core::sync::atomic::fence(Ordering::SeqCst);
    percpu::set_current_tcb(next as *mut ThreadControlBlock);
    // SAFETY: those of `next`, that runs here from now on.
    unsafe {
        percpu::set_held_end(next.held_end);
        percpu::set_landing(next.landing);
    }

    if cpu_idx < MAX_CPUS {
        // SAFETY: cpu_idx < MAX_CPUS; exclusive access to current core's per-CPU
        // slot (no cross-CPU mutable sharing). Ring 0, preemption off.
        let switch_tsc = tsc::read_tsc();
        let cpu_data = unsafe { percpu::per_cpu_mut(cpu_idx) };
        cpu_data.ctx_switch_count = cpu_data.ctx_switch_count.wrapping_add(1);
        cpu_data.last_switch_tsc = switch_tsc;
        LAST_VRUNTIME_TSC[cpu_idx].store(switch_tsc, Ordering::Release);
        CURRENT_THREAD_PER_CPU[cpu_idx]
            .store(next as *mut ThreadControlBlock as usize, Ordering::Release);
    }
}

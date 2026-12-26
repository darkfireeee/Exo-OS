// kernel/src/process/thread/creation.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// POSIX thread creation <500ns (Exo-OS Layer 1.5)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Performance target: creation <500ns measured from clone() syscall.
//
// create_thread() sequence:
//   1. Allocate TID.
//   2. Create ProcessThread (kernel stack + TCB).
//   3. Configure entry point + user stack.
//   4. Configure TLS.
//   5. Register in PCB (inc_threads).
//   6. Enqueue into run queue.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::process::core::pcb::{process_flags, ProcessControlBlock};
use crate::process::core::pid::{Tid, TID_ALLOCATOR};
use crate::process::core::tcb::{ProcessThread, ThreadAddress};
use crate::process::lifecycle::fork::{init_fork_child_kstack_frame, ForkChildRegs};
use crate::scheduler::core::preempt::{PreemptGuard, MAX_CPUS};
use crate::scheduler::core::task::CpuId;
use alloc::boxed::Box;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

#[cfg(target_arch = "x86_64")]
extern "C" {
}

/// Thread creation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadCreateError {
    TidExhausted,
    OutOfMemory,
    TooManyThreads,
    InvalidCpu,
    ProcessExiting,
    StackSetupFailed,
}

/// Handle to a created thread.
pub struct ThreadHandle {
    pub tid: Tid,
    pub thread: *mut ProcessThread,
}

// SAFETY: transferred from a single producer thread.
unsafe impl Send for ThreadHandle {}

/// Parameters for Linux-ABI `clone()` thread creation (`CLONE_THREAD`),
/// resuming in child at `child_rip` on `child_rsp` with `rax = 0`.
pub struct CloneThreadParams<'a> {
    pub pcb: &'a ProcessControlBlock,
    pub parent: &'a ProcessThread,
    pub child_rip: u64,
    pub child_rsp: u64,
    pub parent_rflags: u64,
    pub regs: ForkChildRegs,
    pub tls_base: u64,
    pub detached: bool,
    pub target_cpu: u32,
    pub ptid_ptr: u64,
    pub ctid_ptr: u64,
    pub clear_child_tid: u64,
}

#[inline]
fn validate_and_publish_thread(
    pcb: &ProcessControlBlock,
    thread_ptr: *mut ProcessThread,
    tid: Tid,
    target_cpu: u32,
    ptid_ptr: u64,
    ctid_ptr: u64,
) -> Result<(), ThreadCreateError> {
    if ptid_ptr != 0 {
        let _ = crate::syscall::validation::write_user_typed::<u32>(ptid_ptr, tid.0);
    }
    if ctid_ptr != 0 {
        let _ = crate::syscall::validation::write_user_typed::<u32>(ctid_ptr, tid.0);
    }

    if !pcb.register_thread_ptr(thread_ptr) {
        unsafe {
            drop(Box::from_raw(thread_ptr));
        }
        TID_ALLOCATOR.free(tid.0);
        return Err(ThreadCreateError::TooManyThreads);
    }

    pcb.inc_threads();

    {
        let _preempt = PreemptGuard::new();
        if target_cpu as usize >= MAX_CPUS {
            pcb.dec_threads();
            pcb.unregister_thread_ptr(thread_ptr);
            unsafe {
                drop(Box::from_raw(thread_ptr));
            }
            TID_ALLOCATOR.free(tid.0);
            return Err(ThreadCreateError::InvalidCpu);
        }
        unsafe {
            let tcb_ptr = NonNull::new_unchecked((*thread_ptr).tcb_ptr());
            crate::scheduler::core::switch::start_thread(CpuId(target_cpu), tcb_ptr);
        }
    }

    Ok(())
}

/// Creates a new POSIX thread from standard Linux 5-argument `clone()` syscall frame.
pub fn create_cloned_thread(params: &CloneThreadParams<'_>) -> Result<ThreadHandle, ThreadCreateError> {
    let pcb = params.pcb;
    if pcb.is_exiting() || (pcb.flags.load(Ordering::Acquire) & process_flags::EXECING) != 0 {
        return Err(ThreadCreateError::ProcessExiting);
    }
    if params.child_rsp == 0 {
        return Err(ThreadCreateError::StackSetupFailed);
    }
    if !crate::process::oom::may_create_thread(pcb.pid) {
        return Err(ThreadCreateError::TidExhausted);
    }

    let tid_raw = TID_ALLOCATOR
        .alloc()
        .map_err(|_| ThreadCreateError::TidExhausted)?;
    let tid = Tid(tid_raw);
    let cr3 = pcb.cr3.load(Ordering::Relaxed);
    let mut thread = ProcessThread::new(
        tid,
        pcb.pid,
        cr3,
        params.parent.sched_tcb.policy,
        params.parent.sched_tcb.priority,
    )
    .ok_or_else(|| {
        TID_ALLOCATOR.free(tid_raw);
        ThreadCreateError::OutOfMemory
    })?;

    unsafe {
        init_fork_child_kstack_frame(
            &mut thread,
            &params.parent.sched_tcb,
            params.child_rip,
            params.child_rsp,
            params.parent_rflags,
            &params.regs,
        );
        thread.addresses = ThreadAddress {
            stack_base: params.child_rsp.saturating_sub(8 * 1024 * 1024),
            stack_size: 8 * 1024 * 1024,
            entry_point: params.child_rip,
            initial_rsp: params.child_rsp,
            tls_base: params.tls_base,
            entry_arg0: 0,
            pthread_ptr: params.ptid_ptr,
            sigaltstack_base: 0,
            sigaltstack_size: 0,
        };
        thread.sched_tcb.fs_base = params.tls_base;
        thread.sched_tcb.user_gs_base = params.parent.sched_tcb.user_gs_base;
        thread.sched_tcb.set_cpu_affinity_mask(params.parent.sched_tcb.cpu_affinity_mask());
        thread.tls_gs_base.store(params.tls_base, Ordering::Release);
        if params.detached {
            thread.detached.store(true, Ordering::Relaxed);
        }
        if params.clear_child_tid != 0 {
            thread
                .clear_child_tid
                .store(params.clear_child_tid, Ordering::Release);
        }
    }

    let thread_ptr = Box::into_raw(thread);
    validate_and_publish_thread(
        pcb,
        thread_ptr,
        tid,
        params.target_cpu,
        params.ptid_ptr,
        params.ctid_ptr,
    )?;

    Ok(ThreadHandle {
        tid,
        thread: thread_ptr,
    })
}

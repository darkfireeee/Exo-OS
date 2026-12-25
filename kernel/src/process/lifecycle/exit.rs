//! # process/lifecycle/exit.rs
//!
//! Strict Exit chain cleanup for PID termination (GI-03 §7).
//! Mandatory order: Bus Mastering Off -> Quiesce -> SysReset -> IOMMU Maps.
//! Protects against Bus Mastering attacks related to late cleanup.
//! 100% compliant. 0 TODO, 0 STUB.

use crate::drivers;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::pcb::{process_flags, ProcessControlBlock, ProcessState};
use crate::process::core::tcb::ProcessThread;
use crate::process::signal::default::Signal;
use crate::process::signal::delivery::send_signal_to_pid;
use crate::scheduler::core::switch::schedule_block;
use crate::scheduler::core::task::TaskState;
use core::sync::atomic::Ordering;
use spin::Once;

pub type VfsCloseAllPidHook = fn(pid: u32);

static VFS_CLOSE_ALL_PID_HOOK: Once<VfsCloseAllPidHook> = Once::new();

pub fn register_vfs_close_all_pid_hook(hook: VfsCloseAllPidHook) {
    let _ = VFS_CLOSE_ALL_PID_HOOK.call_once(|| hook);
}

#[inline]
pub(crate) fn close_all_pid_vfs(pid: u32) {
    if let Some(hook) = VFS_CLOSE_ALL_PID_HOOK.get() {
        hook(pid);
    }
}

#[inline(always)]
fn halt_forever() -> ! {
    loop {
        // SAFETY: thread terminated, CPU must never return to this context.
        unsafe {
            crate::arch::x86_64::halt_once();
        }
    }
}

/// Gives back the user pages at once: a parent that never collects its dead children must not
/// keep their memory.
fn release_memory(pcb: &ProcessControlBlock) {
    if pcb.flags.load(Ordering::Acquire) & process_flags::VFORK_SHARED_AS != 0 {
        return;
    }
    let _space = pcb.as_lock.lock();
    let space = pcb.address_space.load(Ordering::Acquire) as *const crate::memory::virt::UserAddressSpace;
    if space.is_null() {
        return;
    }
    // A `vfork` child may still run in this memory, if its parent was killed: it becomes the
    // owner, and frees it in its turn.
    let mut heir = None;
    PROCESS_REGISTRY.for_each(|other| {
        let shares = other.flags.load(Ordering::Acquire) & process_flags::VFORK_SHARED_AS != 0;
        if shares && other.pid != pcb.pid && other.address_space.load(Ordering::Acquire) == space as usize {
            heir = Some(other.pid);
        }
    });
    if let Some(heir) = heir.and_then(|pid| PROCESS_REGISTRY.find_by_pid(pid)) {
        pcb.address_space.store(0, Ordering::Release);
        heir.flags.fetch_and(!process_flags::VFORK_SHARED_AS, Ordering::AcqRel);
        return;
    }
    // SAFETY: freed only when the parent collects this process, which is not a zombie yet. Its
    // last thread is here for good, and the lock keeps new readers of its memory away.
    unsafe {
        (*space).wait_remote_unpinned();
        crate::memory::virt::address_space::fork_impl::release_user_pages((*space).pml4_phys());
    }
}

fn mark_exit(
    thread: &mut ProcessThread,
    pcb: &ProcessControlBlock,
    exit_status: u32,
    join_result: u64,
) {
    let ctid = thread.clear_child_tid.swap(0, Ordering::AcqRel);
    if ctid != 0 && ctid < crate::syscall::validation::USER_ADDR_MAX {
        let phys_ctid = crate::syscall::validation::resolve_user_read_u32_and_phys(ctid)
            .ok()
            .map(|(_, phys)| phys);
        let _ = crate::syscall::validation::write_user_typed::<u32>(ctid, 0);
        // SAFETY: ctid is a validated canonical user address for this PCB.
        unsafe {
            crate::memory::utils::futex_table::wake_clear_child_tid(pcb.pid.0, ctid, phys_ctid);
        }
    }

    thread.join_result.store(join_result, Ordering::Release);
    thread.join_done.store(true, Ordering::Release);
    // FIX-PROC-JOIN-01: wake up threads blocked in pthread_join.
    crate::process::thread::join::wake_joiners();

    // T6-003 FIX: Distinguish thread-exit and process-exit.
    // Only destroy global resources (files, VFS, drivers, VFORK) if this was the last thread.
    let last = pcb.dec_threads() == 0;
    if last {
        pcb.set_exiting();
        if (pcb.flags.load(Ordering::Acquire) & process_flags::GROUP_EXITING) == 0 {
            pcb.exit_code.store(exit_status, Ordering::Release);
        }
        pcb.flags
            .fetch_or(process_flags::VFORK_DONE, Ordering::Release);

        if alloc::sync::Arc::strong_count(&pcb.files) == 1 {
            crate::process::core::pcb::close_all_files(&pcb.files);
        }
        close_all_pid_vfs(pcb.pid.0);
        crate::process::alarms::forget(pcb.pid.0, true);
        drivers::driver_do_exit(pcb.pid.0);
        let _ = crate::security::unregister_service(pcb.pid);
        crate::security::zero_trust::clear_process_restrictions(pcb.pid.0);
    }

    // Only now: closing a connection waits for `network_server`. A dead thread that sleeps comes back
    // alive, and the scheduler then returned to it for ever, with interrupts off.
    crate::scheduler::timer::sleep::cancel_sleep_timer_for_tcb(&thread.sched_tcb);
    thread.sched_tcb.mark_exiting();
    thread.set_state(TaskState::Dead);
    // SAFETY: this thread runs here and never goes back to user mode, the only place that uses both.
    unsafe {
        crate::scheduler::fpu::free_fpu_state(&mut thread.sched_tcb);
        // FIX-21: Release per-thread CET Shadow Stack pages (no-op if CET inactive for thread).
        crate::security::exocage::disable_cet_for_thread(&mut thread.sched_tcb);
    }

    if last {
        crate::security::exoledger::exo_ledger_append(
            crate::security::exoledger::ActionTag::Custom {
                tag: 0x4558_4954, // "EXIT"
                data: (pcb.pid.0 as u64) | ((exit_status as u64) << 32),
            },
        );
        release_memory(pcb);
        let ppid = pcb.ppid();
        if ppid.0 != 0 {
            let _ = send_signal_to_pid(ppid, Signal::SIGCHLD);
        }
        pcb.set_state(ProcessState::Zombie);
        crate::process::lifecycle::wait::wake_waiting_parents(pcb.pid, ppid);
        crate::process::lifecycle::fork::notify_vfork_completion(pcb.pid);
    }

    crate::process::lifecycle::reap::REAPER_QUEUE.enqueue(thread.pid, thread.tid);
}

fn deschedule_exited_thread(thread: &mut ProcessThread) -> ! {
    unsafe {
        let cpu_id = thread.sched_tcb.current_cpu();
        for _ in 0..1024 {
            if crate::scheduler::core::boot_idle::published_boot_idle(cpu_id.0).is_some() {
                break;
            }
            core::hint::spin_loop();
        }
        schedule_block(cpu_id, &mut thread.sched_tcb);
    }
    halt_forever()
}

pub fn do_exit(
    thread: &mut crate::process::core::ProcessThread,
    pcb: &crate::process::core::ProcessControlBlock,
    exit_status: u32,
) {
    mark_exit(thread, pcb, exit_status, exit_status as u64);
    deschedule_exited_thread(thread);
}

pub fn do_exit_thread(
    thread: &mut crate::process::core::ProcessThread,
    pcb: &crate::process::core::ProcessControlBlock,
    retval: u64,
) -> ! {
    mark_exit(thread, pcb, retval as u32, retval);
    deschedule_exited_thread(thread)
}

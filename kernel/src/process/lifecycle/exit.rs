//! # process/lifecycle/exit.rs
//!
//! Strict Exit chain cleanup for PID termination (GI-03 §7).
//! Mandatory order: Bus Mastering Off -> Quiesce -> SysReset -> IOMMU Maps.
//! Protects against Bus Mastering attacks related to late cleanup.
//! 100% compliant. 0 TODO, 0 STUB.

use crate::arch::x86_64::smp::kernel_lock;
use crate::drivers;
use crate::memory::virt::address_space::tlb;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::core::pcb::{process_flags, ProcessControlBlock, ProcessState};
use crate::process::core::pid::{Pid, Tid};
use crate::process::core::tcb::ProcessThread;
use crate::process::signal::default::Signal;
use crate::scheduler::core::switch::schedule_block;
use crate::scheduler::core::task::TaskState;
use core::sync::atomic::Ordering;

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
/// keep their memory. Unless another process has the same memory: it frees it in its turn.
///
/// The others go on meanwhile: for them, the process has no memory any more.
fn release_memory(pcb: &ProcessControlBlock) {
    let space = {
        let _space = pcb.as_lock.lock();
        let space = pcb.address_space.swap(0, Ordering::AcqRel) as *const crate::memory::virt::UserAddressSpace;
        // SAFETY: freed only when the parent collects this process, which is not a zombie yet, or by the others who
        // have it once this one has left.
        if space.is_null() || unsafe { (*space).leave_to_others() } {
            return;
        }
        space
    };
    // SAFETY: as above. The last thread of the process is here for good, and nobody finds its memory any more: those who
    // had found it are waited for.
    unsafe {
        (*space).wait_remote_unpinned();
        crate::process::oom::give_back(|pause| {
            let root = (*space).pml4_phys();
            let release = || crate::memory::virt::address_space::fork_impl::release_user_pages(root, pause);
            // Pages that nobody else has, or that are counted one by one. Another thread that is about to leave its
            // processor may still have the tables there.
            if tlb::runs_only_here(root) { kernel_lock::with_others(release) } else { release() }
            (*space).forget_areas(pause);
        });
    }
    // For the parent, that frees the rest.
    pcb.address_space.store(space as usize, Ordering::Release);
}

/// Nobody waits for the children of a dead process: the reaper collects those that are dead, or will be. Those that have
/// asked for it (`PR_SET_PDEATHSIG`) are told.
fn disown_children(ending: &ProcessControlBlock) {
    // Most programs never have any: the others are not looked at for nothing.
    if ending.flags.load(Ordering::Acquire) & process_flags::HAS_MADE_CHILDREN == 0 {
        return;
    }
    let parent = ending.pid;
    PROCESS_REGISTRY.for_each(|child| {
        if child.ppid() == parent {
            child.ppid.store(Pid::NOBODY.0, Ordering::Release);
            if child.state() == ProcessState::Zombie {
                crate::process::lifecycle::reap::thread_has_ended(child.pid, Tid::INVALID, false);
            } else if let Ok(signal @ 1..) = u8::try_from(child.pdeathsig()) {
                // It is alive, and the number was checked: only a full queue of real-time signals can refuse.
                let _is_told = crate::process::signal::delivery::send_signal_number_to_pid(child.pid, signal).is_ok();
            }
        }
    });
}

/// Tells the parent how its child has ended. A parent that has asked not to know (`SIGCHLD` ignored, or `SA_NOCLDWAIT`)
/// has nobody to wait for: the child goes at once.
pub(crate) fn tell_parent_of_the_end(child: &ProcessControlBlock) {
    use crate::process::signal::{default::{SigAction, SigActionKind}, delivery::send_to_process, queue::SigInfo};
    const CLD_EXITED: i32 = 1;
    const CLD_KILLED: i32 = 2;
    const CLD_DUMPED: i32 = 3;
    const IGNORED: u64 = 1;
    let parent = child.ppid();
    if parent == Pid::IDLE || parent == Pid::NOBODY {
        return;
    }
    let Some(pcb) = PROCESS_REGISTRY.find_by_pid(parent) else { return };
    let code = child.exit_code.load(Ordering::Acquire);
    let (code, status) = match code & 0x8000_0000 {
        0 => (CLD_EXITED, (code & 0xFF) as i32),
        _ if code & 0x80 != 0 => (CLD_DUMPED, (code & 0x7F) as i32),
        _ => (CLD_KILLED, (code & 0x7F) as i32),
    };
    let signal = Signal::SIGCHLD.number();
    // It may be ending too.
    let _is_told = send_to_process(parent, SigInfo { status, ..SigInfo::from_program(signal, code, child.pid.0, child.get_creds().uid) }).is_ok();
    let action = pcb.sig_handlers.lock().get(signal);
    if action.kind == SigActionKind::Ignore && action.handler == IGNORED || action.flags & SigAction::SA_NOCLDWAIT != 0 {
        child.ppid.store(Pid::NOBODY.0, Ordering::Release);
    }
}

/// Whether the end of this process concerns nobody but those who share a file or a page with it: it is no server, nobody can
/// send it a message, and it drives no device.
fn is_ordinary(pcb: &ProcessControlBlock) -> bool {
    use crate::security::{service_class_of, ServiceClass};
    let pid = pcb.pid.0;
    service_class_of(pcb.pid) == ServiceClass::Unknown
        && crate::ipc::channel::raw::count_mailboxes_for_pid(pid) == 0
        && !drivers::has_a_device(pid)
}

/// All that the last thread of a process gives back before it ends. The others may do the same meanwhile, if the process
/// [`is_ordinary`]: each table of the kernel that it leaves has its lock.
fn give_everything_back(pcb: &ProcessControlBlock) {
    let pid = pcb.pid.0;
    if alloc::sync::Arc::strong_count(&pcb.files) == 1 {
        crate::process::core::pcb::close_all_files(pid, &pcb.files);
    }
    crate::process::alarms::forget(pid, true);
    drivers::driver_do_exit(pid);
    crate::syscall::table::ipc::forget_process(pid);
    crate::security::capability::service_tokens::forget_process(pid);
    crate::security::capability::places::forget_process(pid);
    let _ = crate::security::unregister_service(pcb.pid);
    crate::security::zero_trust::clear_process_restrictions(pid);
    release_memory(pcb);
}

fn mark_exit(thread: &mut ProcessThread, pcb: &ProcessControlBlock, exit_status: u32) {
    // From here on, a fault of the kernel does not begin the end again: see `bury`.
    thread.end.store(LEAVING, Ordering::Release);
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

    // T6-003 FIX: Distinguish thread-exit and process-exit.
    // Only destroy global resources (files, VFS, drivers, VFORK) if this was the last thread.
    let last = pcb.dec_threads() == 0;
    thread.end.store(if last { LAST } else { NOT_LAST }, Ordering::Release);
    if last {
        pcb.set_exiting();
        if (pcb.flags.load(Ordering::Acquire) & process_flags::GROUP_EXITING) == 0 {
            pcb.exit_code.store(exit_status, Ordering::Release);
        }
        pcb.flags
            .fetch_or(process_flags::VFORK_DONE, Ordering::Release);

        if is_ordinary(pcb) {
            kernel_lock::with_others(|| give_everything_back(pcb));
        } else {
            give_everything_back(pcb);
        }
    }

    say_goodbye(thread, pcb, exit_status, last);
}

/// Steps of the end of a thread (`ProcessThread::end`).
const LEAVING: u8 = 1;
/// The process still counts other threads, or none.
const NOT_LAST: u8 = 2;
const LAST: u8 = 3;
/// Everybody knows.
const TOLD: u8 = 4;

/// The end of a thread that has met a fault of the kernel while it was ending: what it had left to give back is lost, but its
/// parent is told.
pub fn bury(thread: &mut ProcessThread, pcb: &ProcessControlBlock) -> ! {
    // Nobody will need them, and their place may be what is damaged: a change of thread stores nothing there any more.
    thread.sched_tcb.fpu_state_ptr = 0;
    let last = match thread.end.load(Ordering::Acquire) {
        LEAVING => pcb.dec_threads() == 0,
        step => step == LAST,
    };
    if thread.end.swap(TOLD, Ordering::AcqRel) != TOLD {
        if last {
            pcb.set_exiting();
            if pcb.flags.fetch_or(process_flags::VFORK_DONE, Ordering::AcqRel) & process_flags::GROUP_EXITING == 0 {
                pcb.exit_code.store(0x8000_0000 | u32::from(Signal::SIGKILL.number()), Ordering::Release);
            }
        }
        say_goodbye(thread, pcb, pcb.exit_code.load(Ordering::Acquire), last);
    }
    thread.set_state(TaskState::Dead);
    deschedule_exited_thread(thread)
}

/// The thread is dead from now on. If it was the last one, its parent is told.
fn say_goodbye(thread: &mut ProcessThread, pcb: &ProcessControlBlock, exit_status: u32, last: bool) {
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

    let mut is_collected_soon = false;
    if last {
        crate::security::exoledger::exo_ledger_append(
            crate::security::exoledger::ActionTag::Custom {
                tag: 0x4558_4954, // "EXIT"
                data: (pcb.pid.0 as u64) | ((exit_status as u64) << 32),
            },
        );
        disown_children(pcb);
        let ppid = pcb.ppid();
        tell_parent_of_the_end(pcb);
        pcb.set_state(ProcessState::Zombie);
        is_collected_soon = crate::process::lifecycle::wait::wake_waiting_parent(ppid);
        crate::process::lifecycle::fork::notify_vfork_completion(pcb.pid);
    }

    crate::process::lifecycle::reap::thread_has_ended(thread.pid, thread.tid, is_collected_soon);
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
    mark_exit(thread, pcb, exit_status);
    deschedule_exited_thread(thread);
}

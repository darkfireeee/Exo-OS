//! # scheduler/smp/placement.rs — Which processor runs a program
//!
//! A thread runs on one processor, the least busy one when it starts, until it ends. The threads of a
//! program are spread like the programs themselves.
//!
//! The servers start on the first processor, with the devices and the threads of the kernel: they
//! talk to each other all the time. A server that sleeps goes to the processor of the program that asks it
//! something ([`bring_here`]): this one sleeps until the answer, and its processor would do nothing. Waking another
//! one costs more than most answers.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};

use super::topology::nr_cpus;
use crate::arch::x86_64::smp::ready::is_ready;
use crate::scheduler::core::runqueue::run_queue;
use crate::scheduler::core::switch::CURRENT_THREAD_PER_CPU;
use crate::scheduler::core::task::{CpuId, SchedPolicy, TaskState, ThreadControlBlock};

/// Processor of the servers, of the interrupts of devices and of the threads of the kernel.
pub const FIRST: CpuId = CpuId(0);

/// The processor chosen last: among equals, the next one is taken.
static LAST: AtomicU32 = AtomicU32::new(0);

/// Chooses the processor of a new process or thread, started by a thread that runs on `parent`.
///
/// # Safety
/// The run queues are ready, and the caller has the lock of the kernel.
pub unsafe fn for_new_thread(is_server: bool, parent: CpuId) -> CpuId {
    let count = nr_cpus() as u32;
    if is_server || count <= 1 {
        return FIRST;
    }
    let chosen = least_busy(count, LAST.load(Ordering::Relaxed), parent.0, |cpu| {
        // SAFETY: `least_busy` only gives numbers below `count`.
        is_ready(cpu).then(|| unsafe { tasks_ready(cpu) })
    });
    LAST.store(chosen, Ordering::Relaxed);
    CpuId(chosen)
}

/// Brings a server that sleeps to this processor, whose program is about to sleep until its answer. The server stays
/// where it is if somebody else waits for this processor.
///
/// # Safety
/// `thread` is alive and the only one of a server, no run queue is locked, and the caller has the lock of the
/// kernel: no processor is in the middle of a switch.
pub unsafe fn bring_here(thread: NonNull<ThreadControlBlock>) {
    let here = CpuId(crate::arch::x86_64::smp::percpu::current_cpu_id());
    // SAFETY: contract of this function.
    let tcb = unsafe { thread.as_ref() };
    tcb.set_server();
    let from = tcb.current_cpu();
    let is_on_a_processor = CURRENT_THREAD_PER_CPU.iter().any(|current| current.load(Ordering::Acquire) == thread.as_ptr() as usize);
    let can_move = tcb.state() == TaskState::Sleeping && !tcb.is_queued() && !is_on_a_processor;
    if from == here || !can_move || !is_ready(here.0) || !matches!(tcb.policy, SchedPolicy::Normal | SchedPolicy::Batch) {
        return;
    }
    // Each queue is locked until the end of its line or block.
    let clock = {
        // SAFETY: this processor runs tasks, and no queue is locked.
        let queue = unsafe { run_queue(here) };
        if queue.nr_running_usize() != 0 {
            return;
        }
        queue.clock()
    };
    // SAFETY: as above.
    let former_clock = unsafe { run_queue(from) }.clock();
    tcb.vruntime.store(on_another_clock(tcb.vruntime.load(Ordering::Acquire), former_clock, clock), Ordering::Release);
    tcb.assign_cpu(here);
    tcb.set_cpu_affinity_single(here);
}

/// True if `woken` takes the processor from the thread that has it. A server finishes what it does, then sleeps:
/// everybody would wait for it, and the one that it has just answered may never stop. The tick still ends its turn.
pub fn takes_over(woken: &ThreadControlBlock, cpu: usize) -> bool {
    let current = CURRENT_THREAD_PER_CPU[cpu].load(Ordering::Acquire) as *const ThreadControlBlock;
    // SAFETY: the thread that has a processor is alive.
    let is_server_at_work = unsafe { current.as_ref() }.is_some_and(|current| current.is_server() && current.state() == TaskState::Running);
    !is_server_at_work || !matches!(woken.policy, SchedPolicy::Normal | SchedPolicy::Batch)
}

/// The turn of a thread is the time that it has had, against the clock of its processor. Each processor has its own:
/// kept as it is on another one, it could mean hours of waiting, or hours alone.
fn on_another_clock(vruntime: u64, former_clock: u64, clock: u64) -> u64 {
    match vruntime.checked_sub(former_clock) {
        Some(ahead) => clock.saturating_add(ahead),
        None => clock.saturating_sub(former_clock - vruntime),
    }
}

/// Tasks that want this processor now, the running one included.
///
/// # Safety
/// `cpu` is one of those that run tasks, and the caller has the lock of the kernel.
unsafe fn tasks_ready(cpu: u32) -> usize {
    let current = CURRENT_THREAD_PER_CPU[cpu as usize].load(Ordering::Acquire) as *const ThreadControlBlock;
    // SAFETY: the current task of a processor is alive, and no processor changes it without the lock.
    let is_working = !current.is_null() && unsafe { !(*current).is_idle() };
    // SAFETY: contract of this function.
    unsafe { run_queue(CpuId(cpu)) }.nr_running_usize() + usize::from(is_working)
}

/// Among equals, the first processor comes after the others, and that of the parent comes last: the
/// parent goes on, and may be about to work with its child. `tasks` gives `None` for a processor
/// that runs no program.
fn least_busy(count: u32, last: u32, parent: u32, tasks: impl Fn(u32) -> Option<usize>) -> u32 {
    let others = count - 1;
    let candidates = (0..others).map(|i| 1 + (last + i) % others).filter(|&cpu| cpu != parent);
    let candidates = candidates.chain([FIRST.0, parent]);
    let busy = candidates.filter_map(|cpu| Some((cpu, tasks(cpu)?)));
    busy.min_by_key(|(_, tasks)| *tasks).map_or(FIRST.0, |(cpu, _)| cpu)
}

#[cfg(test)]
mod tests {
    use super::{least_busy, on_another_clock};

    #[test]
    fn a_thread_keeps_its_turn_on_another_clock() {
        const HOUR: u64 = 3_600_000_000_000;
        for (former, new) in [(0, 0), (HOUR, 5), (5, HOUR), (HOUR, 9 * HOUR)] {
            assert_eq!(on_another_clock(former, former, new), new);
            assert_eq!(on_another_clock(former + 700, former, new), new + 700);
        }
        // One that has slept is behind: never before zero, and the queue limits its advance.
        assert_eq!(on_another_clock(HOUR - 300, HOUR, 2 * HOUR), 2 * HOUR - 300);
        assert_eq!(on_another_clock(0, HOUR, 5), 0);
        assert_eq!(on_another_clock(u64::MAX, 0, 5), u64::MAX);
    }

    #[test]
    fn programs_are_spread() {
        let idle = |_| Some(0);
        let mut last = 0;
        let chosen: [u32; 7] = core::array::from_fn(|_| {
            last = least_busy(4, last, 0, idle);
            last
        });
        assert_eq!(chosen, [1, 2, 3, 1, 2, 3, 1]);
        assert_eq!(least_busy(2, 1, 0, idle), 1);
    }

    #[test]
    fn busy_processors_are_avoided() {
        assert_eq!(least_busy(4, 0, 0, |cpu| Some([0, 2, 1, 2][cpu as usize])), 0);
        assert_eq!(least_busy(4, 3, 0, |cpu| Some([1, 2, 1, 2][cpu as usize])), 2);
        assert_eq!(least_busy(4, 1, 0, |cpu| Some([5, 3, 3, 3][cpu as usize])), 2);
    }

    #[test]
    fn a_child_leaves_the_processor_of_its_parent() {
        assert_eq!(least_busy(4, 1, 2, |_| Some(1)), 3);
        assert_eq!(least_busy(2, 1, 1, |_| Some(1)), 0);
        // Unless all the others have more to do.
        assert_eq!(least_busy(4, 1, 2, |cpu| Some([3, 2, 1, 2][cpu as usize])), 2);
    }

    #[test]
    fn processors_that_are_not_ready_get_nothing() {
        assert_eq!(least_busy(4, 0, 0, |cpu| (cpu != 2).then_some([9, 1, 0, 0][cpu as usize])), 3);
        assert_eq!(least_busy(4, 0, 0, |cpu| (cpu == 0).then_some(50)), 0);
        assert_eq!(least_busy(4, 0, 0, |_| None), 0);
    }
}

//! # scheduler/smp/placement.rs — Which processor runs a program
//!
//! All the threads of a process run on one processor, chosen when the process starts, until it ends.
//! Two programs do run at the same time, but never two threads of the same one. So nothing of
//! what a process owns alone (address space, open files, threads) is used by two processors at
//! once, not even between two instructions of a program, where the lock of the kernel
//! (`kernel_lock.rs`) does not protect anything.
//!
//! The servers stay on the first processor, with the devices and the threads of the kernel: they
//! talk to each other all the time. Programs go to the least busy of the others.

use core::sync::atomic::{AtomicU32, Ordering};

use super::topology::nr_cpus;
use crate::arch::x86_64::smp::ready::is_ready;
use crate::scheduler::core::runqueue::run_queue;
use crate::scheduler::core::switch::CURRENT_THREAD_PER_CPU;
use crate::scheduler::core::task::{CpuId, ThreadControlBlock};

/// Processor of the servers, of the interrupts of devices and of the threads of the kernel.
pub const FIRST: CpuId = CpuId(0);

/// The processor chosen last: among equals, the next one is taken.
static LAST: AtomicU32 = AtomicU32::new(0);

/// Chooses the processor of a new process, whose parent runs on `parent`.
///
/// # Safety
/// The run queues are ready, and the caller has the lock of the kernel.
pub unsafe fn for_new_process(is_server: bool, parent: CpuId) -> CpuId {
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
    use super::least_busy;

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
